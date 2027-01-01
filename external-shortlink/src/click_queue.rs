use std::{mem::size_of, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    task::JoinHandle,
    time::{self, Instant},
};
use tracing::warn;

use crate::{
    config::Settings,
    database::{Database, DatabaseError},
    domain::{ClickEvent, LinkRecord, click_from_link},
    metrics::Metrics,
};

// Keep a byte budget as well as a slot limit: URLs and request headers vary
// substantially, and the deployed process also needs room for its mapping cache.
const QUEUE_MEMORY_BUDGET: usize = 768 * 1024 * 1024;

struct Visit {
    link: Arc<LinkRecord>,
    clicked_at: DateTime<Utc>,
    ip: Option<String>,
    agent: Option<String>,
    referer: Option<String>,
    _memory: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub struct ClickQueue {
    sender: mpsc::Sender<(Instant, Visit)>,
    memory: Arc<Semaphore>,
    metrics: Arc<Metrics>,
}

impl ClickQueue {
    pub fn start(
        db: Database,
        settings: &Settings,
        metrics: Arc<Metrics>,
    ) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(settings.click_queue_capacity);
        let worker = tokio::spawn(write_batches(
            receiver,
            db,
            settings.click_batch_size,
            settings.click_flush_interval,
            settings.click_insert_timeout,
            metrics.clone(),
        ));
        (
            Self {
                sender,
                memory: Arc::new(Semaphore::new(QUEUE_MEMORY_BUDGET)),
                metrics,
            },
            worker,
        )
    }

    pub async fn writer_stopped(&self) {
        self.sender.closed().await;
    }

    pub fn record(
        &self,
        link: Arc<LinkRecord>,
        ip: Option<String>,
        agent: Option<String>,
        referer: Option<String>,
    ) {
        let Ok(slot) = self.sender.try_reserve() else {
            self.metrics.click_dropped();
            return;
        };
        // Conservatively charge the referenced mapping even when several visits share it.
        let bytes = size_of::<Visit>()
            + size_of::<LinkRecord>()
            + 96
            + link.code.capacity()
            + link.long_url.capacity()
            + [
                &ip,
                &agent,
                &referer,
                &link.short_url,
                &link.scenario_name,
                &link.phone_number,
            ]
            .iter()
            .filter_map(|s| s.as_ref())
            .map(String::capacity)
            .sum::<usize>();
        let Ok(memory) = self.memory.clone().try_acquire_many_owned(bytes as u32) else {
            self.metrics.click_dropped();
            return;
        };
        self.metrics.click_queued();
        slot.send((
            Instant::now(),
            Visit {
                link,
                clicked_at: Utc::now(),
                ip,
                agent,
                referer,
                _memory: memory,
            },
        ));
    }
}

// Fill from the first arrival until the batch is full, its deadline expires,
// or all producers have gone away. Closing the channel bypasses the timer.
async fn collect_batch<T>(
    receiver: &mut mpsc::Receiver<(Instant, T)>,
    batch: &mut Vec<(Instant, T)>,
    limit: usize,
    interval: Duration,
) {
    if receiver.recv_many(batch, limit).await == 0 {
        return;
    }
    let deadline = batch[0].0 + interval;
    while batch.len() < limit && Instant::now() < deadline {
        match time::timeout_at(deadline, receiver.recv_many(batch, limit - batch.len())).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

async fn write_batches(
    mut receiver: mpsc::Receiver<(Instant, Visit)>,
    db: Database,
    limit: usize,
    interval: Duration,
    timeout: Duration,
    metrics: Arc<Metrics>,
) {
    let mut visits = Vec::with_capacity(limit);
    let mut events: Vec<ClickEvent> = Vec::with_capacity(limit);
    let mut target = limit;
    loop {
        collect_batch(&mut receiver, &mut visits, target, interval).await;
        if visits.is_empty() {
            return;
        }
        for (_, visit) in visits.drain(..) {
            let mut event = click_from_link(&visit.link, visit.ip, visit.agent, visit.referer);
            event.clicked_at = visit.clicked_at;
            events.push(event);
        }
        let mut offset = 0;
        let mut count = events.len();
        let mut backoff = Duration::from_secs(1);
        while offset < events.len() {
            let result =
                time::timeout(timeout, db.insert_clicks(&events[offset..offset + count])).await;
            if let Ok(Err(ref error)) = result {
                if let Some(fault) = crate::database::click_storage_fault(error) {
                    metrics.click_store_fault(fault.reason);
                    warn!(
                        reason = fault.reason,
                        action = fault.action,
                        "click batch storage fault"
                    );
                }
            }
            let failure = match result {
                Ok(Ok(())) => {
                    metrics.clicks_finished(count);
                    offset += count;
                    // Grow gradually after a sustained run of successful writes.
                    if count == target {
                        target = (target + target.div_ceil(32)).min(limit);
                    }
                    count = (events.len() - offset).min(target);
                    backoff = Duration::from_secs(1);
                    continue;
                }
                Ok(Err(DatabaseError::Sql(sqlx::Error::Database(ref error)))) => {
                    let code = error.code().unwrap_or_default();
                    // Isolate invalid rows (e.g. a mapping removed after enqueue).
                    // Never let one bad event prevent later visits from flushing.
                    if code.starts_with("22") || code == "23503" {
                        if count > 1 {
                            count = count.div_ceil(2);
                        } else {
                            metrics.click_dropped();
                            metrics.clicks_finished(1);
                            offset += 1;
                            count = (events.len() - offset).min(target);
                            warn!(sqlstate = %code, "discarded invalid click");
                        }
                        continue;
                    }
                    code.into_owned()
                }
                Ok(Err(_)) => "database_error".into(),
                Err(_) => "timeout".into(),
            };
            // Preserve event IDs across ambiguous commits. A batch that is
            // consistently too slow must not block all following clicks.
            if matches!(failure.as_str(), "timeout" | "57014") && count > 1 {
                count = count.div_ceil(2);
                target = target.min(count);
            }
            metrics.postgres_error("insert_click_batch");
            warn!(
                count,
                failure,
                retry_seconds = backoff.as_secs(),
                "click batch flush failed"
            );
            time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
        events.clear();
    }
}

pub async fn drain(mut worker: JoinHandle<()>, metrics: &Metrics) -> Result<()> {
    // The unit gives the process five minutes including in-flight HTTP requests.
    match time::timeout(Duration::from_secs(240), &mut worker).await {
        Ok(result) => result.context("click writer stopped unexpectedly"),
        Err(_) => {
            worker.abort();
            let _ = worker.await;
            anyhow::bail!(
                "shutdown click flush deadline exceeded with {} unconfirmed clicks",
                metrics.pending_clicks()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn collects_on_size_timer_and_close() {
        let (tx, mut rx) = mpsc::channel(10);
        let mut batch = Vec::new();
        let now = Instant::now();
        for n in 0..3 {
            tx.send((now, n)).await.unwrap();
        }
        time::timeout(
            Duration::from_secs(1),
            collect_batch(&mut rx, &mut batch, 2, Duration::from_secs(60)),
        )
        .await
        .unwrap();
        assert_eq!(batch, [(now, 0), (now, 1)]);
        batch.clear();
        collect_batch(&mut rx, &mut batch, 2, Duration::from_millis(5)).await;
        assert!(now.elapsed() >= Duration::from_millis(5));
        assert_eq!(batch, [(now, 2)]);
        batch.clear();
        let old = now - Duration::from_secs(65);
        tx.send((old, 4)).await.unwrap();
        time::timeout(
            Duration::from_secs(1),
            collect_batch(&mut rx, &mut batch, 2, Duration::from_secs(60)),
        )
        .await
        .unwrap();
        assert_eq!(batch, [(old, 4)]);
        batch.clear();
        tx.send((now, 3)).await.unwrap();
        drop(tx);
        time::timeout(
            Duration::from_secs(1),
            collect_batch(&mut rx, &mut batch, 2, Duration::from_secs(60)),
        )
        .await
        .unwrap();
        assert_eq!(batch, [(now, 3)]);
    }
}

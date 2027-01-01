use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use moka::{Expiry, notification::RemovalCause, policy::EvictionPolicy, sync::Cache};
use tokio::sync::OnceCell;

use crate::{
    config::Settings,
    database::{Database, DatabaseError},
    domain::LinkRecord,
};

struct PublicationExpiry(Duration);

impl Expiry<String, Arc<LinkRecord>> for PublicationExpiry {
    fn expire_after_create(
        &self,
        _: &String,
        link: &Arc<LinkRecord>,
        _: Instant,
    ) -> Option<Duration> {
        let age = (Utc::now() - link.published_at)
            .to_std()
            .unwrap_or_default();
        Some(self.0.saturating_sub(age))
    }

    fn expire_after_update(
        &self,
        key: &String,
        link: &Arc<LinkRecord>,
        now: Instant,
        _: Option<Duration>,
    ) -> Option<Duration> {
        self.expire_after_create(key, link, now)
    }
}

type Mappings = Cache<String, Arc<LinkRecord>>;
type Lookup = Result<Option<Arc<LinkRecord>>, Arc<DatabaseError>>;

#[derive(Clone)]
pub struct LinkCache {
    entries: Mappings,
    older: Mappings,
    ttl: Duration,
    loading: Cache<String, Arc<OnceCell<Lookup>>>,
    evicted: Arc<AtomicU64>,
    database_loads: Arc<AtomicU64>,
    budget: u64,
    minimum_weight: u32,
}

impl LinkCache {
    pub fn new(settings: &Settings) -> Self {
        let evicted = Arc::new(AtomicU64::new(0));
        let counter = evicted.clone();
        let budget = settings.cache_budget_bytes;
        // A weight floor also bounds the entry count for very short URLs.
        let minimum_weight = (budget / settings.cache_max_entries).max(1) as u32;
        let budget = budget.min(u64::from(minimum_weight) * settings.cache_max_entries);
        let entries = Cache::builder()
            .max_capacity(budget)
            .eviction_policy(EvictionPolicy::lru())
            .expire_after(PublicationExpiry(settings.cache_ttl))
            .weigher(move |key: &String, link: &Arc<LinkRecord>| {
                Self::weight(key, link).max(minimum_weight)
            })
            .eviction_listener(move |_, _, cause| {
                if cause == RemovalCause::Size {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            })
            .build();
        Self {
            entries,
            // A burst on older links should neither bypass caching nor displace
            // recent publications. Bound this separate working set by weight.
            older: Cache::builder()
                .max_capacity(16 * 1024 * 1024)
                .weigher(|key: &String, link: &Arc<LinkRecord>| Self::weight(key, link))
                .time_to_live(settings.cache_ttl.min(Duration::from_secs(60)))
                .build(),
            ttl: settings.cache_ttl,
            loading: Cache::builder()
                .max_capacity(65536)
                .time_to_idle(Duration::from_secs(60))
                .build(),
            evicted,
            database_loads: Arc::new(AtomicU64::new(0)),
            budget,
            minimum_weight,
        }
    }

    // Include the key, heap allocations, Arc and estimated cache bookkeeping.
    fn weight(key: &str, link: &LinkRecord) -> u32 {
        (size_of::<LinkRecord>()
            + 256
            + key.len()
            + link.code.capacity()
            + link.long_url.capacity()
            + [&link.short_url, &link.phone_number, &link.scenario_name]
                .into_iter()
                .filter_map(Option::as_ref)
                .map(String::capacity)
                .sum::<usize>()) as u32
    }

    pub fn insert(&self, link: Arc<LinkRecord>) -> Arc<LinkRecord> {
        let cache = if link.published_at <= Utc::now() - self.ttl {
            &self.older
        } else {
            &self.entries
        };
        let revision = link.metadata_revision;
        cache
            .entry(link.code.clone())
            .or_insert_with_if(|| link, |existing| existing.metadata_revision < revision)
            .into_value()
    }

    pub fn get(&self, code: &str) -> Option<Arc<LinkRecord>> {
        self.entries.get(code).or_else(|| self.older.get(code))
    }

    pub async fn lookup(&self, db: &Database, code: &str) -> Lookup {
        let slot = self
            .loading
            .get_with_by_ref(code, || Arc::new(OnceCell::new()));
        slot.get_or_init(|| async {
            let result = if let Some(current) = self.get(code) {
                Ok(Some(current))
            } else {
                self.database_loads.fetch_add(1, Ordering::Relaxed);
                db.lookup_link(code)
                    .await
                    .map(|row| row.map(|link| self.insert(Arc::new(link))))
                    .map_err(Arc::new)
            };
            self.loading.invalidate(code);
            result
        })
        .await
        .clone()
    }

    pub async fn preload(&self, db: &Database, settings: &Settings) -> Result<u64, DatabaseError> {
        let now = Utc::now();
        let cutoff = now - settings.cache_ttl;
        let mut cursor = (now, i64::MAX);
        let mut loaded = 0;
        let mut remaining = self.budget;
        loop {
            let page = db
                .preload_links(cutoff, cursor, settings.cache_preload_batch_size)
                .await?;
            let last_page = page.len() < settings.cache_preload_batch_size as usize;
            for link in page {
                cursor = (link.published_at, link.link_id);
                let weight = Self::weight(&link.code, &link).max(self.minimum_weight);
                if u64::from(weight) > remaining {
                    self.entries.run_pending_tasks();
                    return Ok(loaded);
                }
                remaining -= u64::from(weight);
                self.insert(Arc::new(link));
                loaded += 1;
            }
            self.entries.run_pending_tasks();
            if last_page || remaining < self.minimum_weight.into() {
                return Ok(loaded);
            }
            tokio::task::yield_now().await;
        }
    }

    pub fn maintain(&self) {
        self.entries.run_pending_tasks();
        self.loading.run_pending_tasks();
        self.older.run_pending_tasks();
    }

    pub fn metrics(&self) -> String {
        format!(
            "external_shortlink_cache_entries {}\nexternal_shortlink_cache_weight_bytes {}\nexternal_shortlink_cache_budget_bytes {}\nexternal_shortlink_cache_evictions_total {}\nexternal_shortlink_cache_database_loads_total {}\nexternal_shortlink_older_cache_entries {}\n",
            self.entries.entry_count(),
            self.entries.weighted_size(),
            self.budget,
            self.evicted.load(Ordering::Relaxed),
            self.database_loads.load(Ordering::Relaxed),
            self.older.entry_count()
        )
    }
}

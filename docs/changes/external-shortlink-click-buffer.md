# Buffered external redirect clicks

The Rust redirect service enqueues click analytics in memory. A single worker writes batches to PostgreSQL with UUID deduplication and one cursor-ordering lock per transaction. Deploy the external service and its systemd unit to activate the change. The database schema and Yamata client API stay compatible.

The defaults are 1,200,000 queue slots, 2,000 clicks per batch and a three-second flush interval. Large headers and mapping snapshots can exhaust the separate 768 MiB admission budget earlier. Alert on pending clicks and drops. Cached redirects continue during writer outages and queue saturation. Deployments drain accepted clicks on SIGTERM. A crash or an unsuccessful shutdown drain can lose analytics.

The writer measures the flush interval from admission and reduces batch size on timeout. On unexpected writer termination the service exits so systemd can recover. A database outage can still fill the queue and cause drops.

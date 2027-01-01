# External short-link service

`external-shortlink` is a standalone Rust service for public `GET /{code}`
redirects. It deliberately runs on a server separate from the production
application: production publishes immutable mappings through a bearer-authenticated
API and imports click events through an ordered cursor API.

The complete deployment guide for the standalone Debian 12 host is in
[docs/standalone-debian-12.md](docs/standalone-debian-12.md).

For `jzbe.ir`, use the guarded deployment script from the checked-out source:

```sh
sudo ./scripts/deploy-debian-12.sh \
  --api-token-file /root/external-shortlink-api-token \
  --acme-email 'ops@example.com' \
  --configure-ufw
```

The token file is mode `0600`, contains the exact 32+-character URL-safe token
configured on the production host, and is never printed by the script. The script verifies the
Debian release, `debian` deployment account, checkout location, and host
capacity before making deployment changes.

## Design

- **HTTP server:** Axum/Tokio. One multi-threaded Rust process listens only on
  `127.0.0.1:8081`; Nginx owns public TLS and client IP forwarding.
- **Mappings:** PostgreSQL is the source of truth. Its unique code index plus
  a post-insert conflict check make immutable code-to-destination writes
  race-safe without serializing unrelated batches, and mappings are held in a
  bounded concurrent cache. Cache hits serve redirects during database outages.
- **Click buffering:** tracked GETs enqueue in RAM and respond immediately. The writer flushes
  after `EXTERNAL_SHORTLINK_CLICK_FLUSH_INTERVAL_SECONDS` (default 3) or
  `EXTERNAL_SHORTLINK_CLICK_BATCH_SIZE` events (default 2,000). Each batch uses one
  PostgreSQL transaction and stable event UUIDs for idempotent retries.
  The timer starts at enqueue. Timeouts reduce the batch size, which grows again
  after successful writes. A stalled writer can delay persistence beyond the timer.
  If the writer exits unexpectedly, the service shuts down for systemd to restart.
  `EXTERNAL_SHORTLINK_CLICK_QUEUE_CAPACITY` defaults to 1,200,000 slots. A separate
  768 MiB estimated memory budget protects the process when URLs or headers are large.
  At either limit the service drops new analytics and continues serving redirects.
  SIGTERM and Ctrl-C stop new requests and drain admitted events, with up to four minutes
  for the writer after request shutdown. A crash or expired drain deadline can lose pending clicks.
- **Partition safety net:** `clicks_v2` keeps a default partition, so a click is
  never rejected because the partition for its UTC day is missing. Day
  partitions in a rolling window are what retention drops; the default partition
  is drained, never dropped, and holds clicks only while the window is behind.
- **Click retention:** one setting, `EXTERNAL_SHORTLINK_ACK_RETENTION_DAYS`,
  governs the whole click store: the service purges legacy `clicks` rows with
  it, and the daily maintenance unit uses the same value for day partitions and
  `click_event_dedup` rows.
- **Click import:** PostgreSQL assigns the increasing `click_id`. Production
  fetches pages with `after_id`, commits its own import cursor, then
  acknowledges the highest committed ID. Acknowledgements are idempotent.
  Pages are served strictly increasing and de-duplicated. A page that repeats,
  lowers, or omits an ID cannot stall the cursor: the affected rows are
  quarantined with their payload in `external_short_link_click_dead_letters`
  and the cursor advances past everything the page accounted for. A click ID
  held by both the legacy and partitioned tables is served from the partitioned
  table only and logged as a collision, because one click ID identifies one
  click.
- **Operations:** `/healthz`, `/readyz`, and Prometheus `/metrics` are exposed
  only through the proxy configuration. Structured JSON service logs go to
  journald; Nginx writes matching JSON access records and PostgreSQL emits a
  stable identifying prefix to Docker logs.

## Audit logging

Every Rust log record has `component="external_shortlink"` and an `event`
identifier. Request failures additionally include the Nginx-generated
`request_id`; use it to join `/var/log/nginx/external-shortlink.access.log`
to `journalctl -u external-shortlink`. Nginx records method, path, status and
timings but deliberately excludes credentials, request bodies, client IPs and
user-agent data. The service follows the same privacy boundary: it never logs
tokens, destinations, click payloads, phone numbers, client IPs, referers or
user agents.

Investigate warnings and errors with:

```sh
sudo journalctl -u external-shortlink --since '1 hour ago' -o json-pretty
sudo tail -f /var/log/nginx/external-shortlink.access.log
sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml logs -f postgres
```

The service logs state transitions and actionable failures rather than every
successful redirect. Queue admission drops and pending clicks are visible in Prometheus.

## Operations command reference

Run the commands in this section on the dedicated Debian 12 host. The supported
deployment checkout is `/home/debian/Yamata-no-Orochi/external-shortlink`; the
installed release and its Compose file are under `/opt/external-shortlink`.
Do not put API or database secrets on a command line, in shell history, or in
this README.

### First deployment and upgrades

Create the root-only shared-token file once. Its value must exactly match
`EXTERNAL_SHORTLINK_API_TOKEN` on the production application.

```sh
cd /home/debian/Yamata-no-Orochi/external-shortlink
sudo install -o root -g root -m 0600 /dev/null /root/external-shortlink-api-token
sudoedit /root/external-shortlink-api-token

# Optional: generate a suitable value before configuring both systems.
openssl rand -hex 32
```

For the first upgrade from the SQLite-backed service, deploy during a traffic-free
window. Before replacing the binary or applying the schema, the deploy script
checks the configured SQLite queue. If clicks are pending, the legacy service
can continue replaying them into PostgreSQL. Retry deployment after it drains.

Deploy for the first time. Add `--production-ip 'THE_PRODUCTION_EGRESS_IP'`
when the production host has a stable egress address and `/api/` should be
source-IP restricted.

```sh
cd /home/debian/Yamata-no-Orochi/external-shortlink
sudo ./scripts/deploy-debian-12.sh deploy \
  --api-token-file /root/external-shortlink-api-token \
  --acme-email 'ops@example.com' \
  --configure-ufw
```

For an upgrade, first obtain the reviewed source revision as the `debian`
user, confirm the service subtree is clean, then rerun the same guarded deploy
command. The script builds before replacing the running binary and validates
Nginx before reload.

```sh
cd /home/debian/Yamata-no-Orochi
git status --short external-shortlink
git pull --ff-only
cd external-shortlink
sudo ./scripts/deploy-debian-12.sh deploy \
  --api-token-file /root/external-shortlink-api-token
```

### Service lifecycle and health

Use the deployment script for normal lifecycle actions. `stop` stops only the
Rust redirect process; the private PostgreSQL container remains running.

```sh
cd /home/debian/Yamata-no-Orochi/external-shortlink
sudo ./scripts/deploy-debian-12.sh start
sudo ./scripts/deploy-debian-12.sh stop
sudo ./scripts/deploy-debian-12.sh restart
sudo ./scripts/deploy-debian-12.sh status
```

Check liveness, PostgreSQL readiness, the local metrics endpoint, and the
public proxy/TLS path. `curl` is intentionally classified as an automated
visitor for short-code redirects, so use these health endpoints for smoke
tests.

```sh
curl -fsS http://127.0.0.1:8081/healthz
curl -fsS http://127.0.0.1:8081/readyz
curl -fsS http://127.0.0.1:8081/metrics
curl -fsSI --resolve jzbe.ir:443:127.0.0.1 https://jzbe.ir/healthz
sudo systemctl status external-shortlink --no-pager --full
sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml ps
```

### Logs and incident investigation

The supported service-log command reads journald. Use JSON output when you
need to filter the Rust `event` or correlate the Nginx `request_id`.

```sh
cd /home/debian/Yamata-no-Orochi/external-shortlink
sudo ./scripts/deploy-debian-12.sh logs
sudo ./scripts/deploy-debian-12.sh logs --lines 500 --since '2 hours ago'
sudo ./scripts/deploy-debian-12.sh logs --follow

sudo journalctl -u external-shortlink --since '1 hour ago' -o json-pretty
sudo journalctl -u external-shortlink -p warning --since today --no-pager
sudo tail -F /var/log/nginx/external-shortlink.access.log
sudo tail -F /var/log/nginx/external-shortlink.error.log
sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml logs --tail 200 -f postgres
sudo tail -F /var/log/external-shortlink/deploy.log
```

To investigate one failed proxied request, copy its `request_id` from the
Nginx JSON access log and search the application journal:

```sh
sudo grep -F 'REQUEST_ID_FROM_NGINX' /var/log/nginx/external-shortlink.access.log
sudo journalctl -u external-shortlink --since '2 hours ago' -o cat | grep -F 'REQUEST_ID_FROM_NGINX'
```

### Monitoring and capacity

Prometheus should scrape `/metrics` from an address allowed by Nginx. For a
local investigation, save the response and inspect redirect failures,
PostgreSQL failures, queue pressure, and pool timeouts.

```sh
curl -fsS http://127.0.0.1:8081/metrics | tee /tmp/external-shortlink.metrics
rg 'external_shortlink_(redirect_requests_total|postgres_errors_total|postgres_pool_timeouts_total|click_pending|click_dropped_total|mapping_uploads_total)' /tmp/external-shortlink.metrics

df -h / /var/lib/external-shortlink
df -i / /var/lib/external-shortlink
free -h
uptime
sudo du -sh /var/lib/external-shortlink
sudo docker stats --no-stream
```

#### Connect the central Prometheus and Grafana stack

On the `jzbe.ir` host, run the setup script with the **public egress IP of the
server that runs `docker-compose.beta.yml`**. The IP was not included in the
request, so it is intentionally a required argument rather than a hard-coded
value. This installs Debian's node exporter locally and allows that one IP to
scrape the app and host metrics through Nginx/TLS.

```sh
ssh debian@jzbe.ir
cd /home/debian/Yamata-no-Orochi/external-shortlink
sudo ./scripts/deploy-debian-12.sh deploy --api-token-file /root/external-shortlink-api-token
sudo ./scripts/setup-monitoring-debian-12.sh --monitoring-ip 'APP_BETA_PUBLIC_IP'

curl -fsS http://127.0.0.1:9100/metrics | head
sudo nginx -t

# This reaches Nginx through loopback. A plain https://jzbe.ir request made
# on jzbe.ir itself uses its public/NAT source address and correctly returns 403.
curl --resolve jzbe.ir:443:127.0.0.1 -fsSI https://jzbe.ir/metrics
curl --resolve jzbe.ir:443:127.0.0.1 -fsSI https://jzbe.ir/node-metrics
```

The central Prometheus configuration includes the `external_shortlink` and
`external_shortlink_node` HTTPS jobs, while
`docker/prometheus/rules/external-shortlink.yml` provides baseline availability,
5xx, queue-backlog, and click-loss alerts. Apply the configuration on the server
that hosts the production Compose stack:

```sh
cd /path/to/Yamata-no-Orochi
docker compose -f docker-compose.beta.yml exec prometheus-beta \
  promtool check config /etc/prometheus/prometheus.yml
docker compose -f docker-compose.beta.yml exec prometheus-beta \
  wget -qO- --post-data='' http://127.0.0.1:9090/-/reload
```

Useful Grafana/Prometheus expressions include:

```promql
# Redirect p99
histogram_quantile(0.99, sum by (le) (rate(external_shortlink_redirect_latency_seconds_bucket[5m])))

# Redirect 5xx percentage
100 * sum(rate(external_shortlink_redirect_requests_total{status=~"5.."}[5m])) / clamp_min(sum(rate(external_shortlink_redirect_requests_total[5m])), 0.001)

# Pending clicks and queue drop rate
external_shortlink_click_pending
rate(external_shortlink_click_dropped_total[5m])

# Remote host CPU and available memory
100 - (avg by (instance) (rate(node_cpu_seconds_total{job="external_shortlink_node",mode="idle"}[5m])) * 100)
node_memory_MemAvailable_bytes{job="external_shortlink_node"}
```

### PostgreSQL and Nginx maintenance

Check the effective deployment configuration before a manual reload. Let the
deployment script manage service files; use these commands only for diagnosis
or an explicitly reviewed configuration change.

```sh
sudo nginx -t
sudo systemctl reload nginx
sudo systemctl status nginx --no-pager --full
sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml exec -T postgres \
  pg_isready --host 127.0.0.1 --port 5432 --username external_shortlink_admin --dbname external_shortlink
sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml exec -T postgres \
  sh -ceu 'PGPASSWORD="$POSTGRES_PASSWORD" psql --host 127.0.0.1 --port 5432 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" -c "SELECT now(), pg_database_size(current_database());"'
```

For a large existing `links` table, refresh planner statistics and reclaim
reusable space without taking an exclusive table lock:

```sh
sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml \
  exec -T postgres sh -ceu 'PGPASSWORD="$POSTGRES_PASSWORD" psql --host 127.0.0.1 --port 5432 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" -c "VACUUM (ANALYZE, VERBOSE) links"'
```

Do not use `VACUUM FULL` during normal operation: it takes an exclusive lock.

### Backups

Take PostgreSQL dumps to storage outside this VM. Only committed clicks are included.

```sh
sudo install -d -o root -g root -m 0700 /root/external-shortlink-backups
sudo sh -ceu 'docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml exec -T postgres sh -ceu '\''PGPASSWORD="$POSTGRES_PASSWORD" pg_dump --host 127.0.0.1 --port 5432 --username "$POSTGRES_USER" --format=custom --file=- "$POSTGRES_DB"'\'' > /root/external-shortlink-backups/postgres-$(date -u +%Y%m%dT%H%M%SZ).dump'

```

Copy the resulting backup files to encrypted off-host storage and test restore
procedures on a non-production host. A cold mapping lookup requires PostgreSQL. Cached mappings continue to serve while the writer retries.

## API contract

The Rust rewrite keeps the API consumed by Yamata unchanged.

| Endpoint | Authentication | Purpose |
| --- | --- | --- |
| `GET /{code}` | public | enqueue click and redirect human visitors |
| `HEAD /{code}` | public | the same `302` without recording a click |
| `GET /healthz` | public through Nginx | process liveness |
| `GET /readyz` | public through Nginx | PostgreSQL readiness |
| `GET /metrics` | monitoring IP allowlist | Prometheus metrics |
| `POST /api/v1/links/batch` | Bearer token | create or refresh an immutable mapping batch |
| `GET /api/v1/clicks?after_id=N&limit=N` | Bearer token | ordered click page |
| `POST /api/v1/clicks/ack` | Bearer token | acknowledge a committed click cursor |

`POST /api/v1/links/batch` rejects a code whose destination changes with `409`.
It accepts metadata refreshes for the same destination and returns
`{"persisted", "created", "existing"}`. Admin request bodies are capped by
`EXTERNAL_SHORTLINK_MAX_ADMIN_BODY_BYTES`; batches are capped by
`EXTERNAL_SHORTLINK_ADMIN_BATCH_MAX_LINKS`.

`HEAD /{code}` resolves the destination and returns the same `302` but never
records a click: probes, link unfurlers and prefetchers send HEAD, and they are
not clicks. It also needs no durable write, so a cached mapping keeps answering
HEAD while the click store is unavailable.

## Development

Use Rust 1.85 or newer. The repository includes a lockfile, so builds should
normally use `--locked`.

```sh
cd external-shortlink
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo build --release --locked
```

Unit tests do not require PostgreSQL. The Debian runbook explains how to start
the service database for manual/integration validation. The PostgreSQL test is
deliberately ignored unless explicitly requested, so a missing database can
never look like a passing integration test:

```sh
EXTERNAL_SHORTLINK_TEST_DATABASE_URL='postgresql://external_shortlink_runtime:password@127.0.0.1:5433/external_shortlink' \
  cargo test --locked --test postgres -- --ignored
```

## Configuration

Copy [deploy/external-shortlink.env.example](deploy/external-shortlink.env.example)
to `/etc/external-shortlink.env` on the external host. The required values are:

- `EXTERNAL_SHORTLINK_DATABASE_URL` — local, private PostgreSQL URL.
- `EXTERNAL_SHORTLINK_API_TOKEN` — at least 32 URL-safe characters
  (`A-Z`, `a-z`, `0-9`, `.`, `_`, `~`, `-`); this must exactly match the
  production application's token.
- `EXTERNAL_SHORTLINK_ACK_RETENTION_DAYS` — acknowledged click retention in
  days (default `7`). Partitions, deduplication rows, and legacy click rows all
  follow this single value; the deployment refuses to start the maintenance unit
  with anything but a positive integer.

`EXTERNAL_SHORTLINK_BIND_ADDR` defaults to `127.0.0.1:8081`; do not bind it
publicly.

### Redirect cache

The public listener starts immediately. Readiness reports `warming_cache` until
the initial preload finishes. Startup and PostgreSQL recovery load the newest
publications first using the index on `(created_at, link_id)`. Publication time
is the first insert into the external database. Repeat syncs, clicks and restarts
preserve that clock. Older links use a separate 16 MiB cache for at most 60
seconds after lookup or sync, so repeated visits can reuse the result without
evicting recent publications. Concurrent misses for a code share a lookup.
The service compares `metadata_revision` on uploads, lookups and recovery to
keep delayed responses from replacing newer campaign or test metadata.

| Setting | Default | Purpose |
| --- | ---: | --- |
| `EXTERNAL_SHORTLINK_CACHE_TTL_SECONDS` | 86400 | Publication window in seconds |
| `EXTERNAL_SHORTLINK_CACHE_MAX_ENTRIES` | 2000000 | Target maximum resident mappings |
| `EXTERNAL_SHORTLINK_CACHE_PRELOAD_BATCH_SIZE` | 10000 | Rows per preload query |
| `EXTERNAL_SHORTLINK_CACHE_MEMORY_MIB` | 1280 | Estimated weighted capacity in MiB |

Either capacity limit may shorten retention. Each mapping is charged at least
its share of the budget. The estimate includes URL and metadata sizes. Monitor
`external_shortlink_cache_weight_bytes` against `external_shortlink_cache_budget_bytes`,
`external_shortlink_cache_evictions_total`, and actual process RSS. The deployer
replaces the old 50000/25000 default pair, preserves custom capacity values and
retires `EXTERNAL_SHORTLINK_CACHE_PRELOAD_ENTRIES`. Check customized limits before
upgrading. The new 6 GB host profile allows 3 GiB for Rust and 2 GiB for PostgreSQL.
The schema adds `links.metadata_revision` with a zero default and builds the
publication index concurrently. Apply the schema before starting the new binary.
Changing Compose limits can restart PostgreSQL. Plan an upgrade window for the
restart and index build. The queue and cache can fill simultaneously, so allow
headroom for allocator overhead, HTTP requests and active database batches
when raising the cache budget above the default.

For an existing installation, add
`EXTERNAL_SHORTLINK_DB_LOCK_TIMEOUT_SECONDS=10` to
`/etc/external-shortlink.env` before deploying this version. This is separate
from the command timeout so transient PostgreSQL lock holders get a bounded
chance to clear. Also make sure `EXTERNAL_SHORTLINK_ACK_RETENTION_DAYS` is set
there: the deployment now refuses to deploy without it, and the partition
maintenance unit refuses to run without it, because it is the one setting that
governs click retention for partitions, deduplication rows, and legacy rows.

Acknowledged clicks are retained for `EXTERNAL_SHORTLINK_ACK_RETENTION_DAYS`
days. The installed disk guard emits a critical alert and stops redirects when
filesystem usage reaches 90%. Configure host monitoring to alert on `external-shortlink-disk-guard`
journald errors and expand storage; the guard never deletes retained click
events.

## PostgreSQL maintenance

The deployment applies the idempotent `schema.sql` file on every release. Its
retention index is built with `CREATE INDEX CONCURRENTLY`, so deploying the
retention-query improvement does not block redirect traffic. Do not wrap that
file in a transaction.

`maintain-click-partitions.sql` runs daily through
`external-shortlink-partitions.timer` as the PostgreSQL administrator, because
the runtime role deliberately has no DDL privileges. It keeps the default
partition present, creates the rolling day-partition window, relocates clicks
the default partition already holds for those days (PostgreSQL refuses to attach
a range while its default holds rows in that range), drops only day partitions
whose rows production has acknowledged and whose day is outside the retention
window, prunes deduplication rows on the same retention, and warns when clicks
remain in the default partition. One day failing to create never stops the rest
of the window, because the default partition serves those clicks meanwhile.

The schema import itself tolerates an uncreatable day partition for the same
reason: it warns, keeps the rows in the default partition, and lets the
maintenance unit relocate them rather than failing a deployment.

Partition privileges need no per-day attention. Every statement names the
`clicks_v2` parent, and PostgreSQL checks privileges on the table named in the
statement, so a day partition created by any role - including a manual
`CREATE TABLE ... PARTITION OF` run as the bootstrap superuser - is immediately
usable by the runtime role as long as the parent grant exists. The deployment
grants are applied by `deploy/postgres-init/20-runtime-role.sh`, and the
maintenance SQL re-asserts the same click-store grants (the partitioned parent,
the legacy table, the deduplication table, the acknowledgement row, `links`, and
the click-ID sequence) on every run, so a revoked parent grant is repaired
without a deployment. Should a privilege problem still break the click store,
the service reports it as a named `permission_denied` fault with the action to
take instead of a generic persistence failure.

After deploying this version to an existing installation with a large `links`
table, run the following once during normal operation to reclaim reusable
space and refresh planner statistics:

```sh
sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml \
  exec -T postgres sh -ceu 'PGPASSWORD="$POSTGRES_PASSWORD" psql --host 127.0.0.1 --port 5432 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" -c "VACUUM (ANALYZE, VERBOSE) links"'
```

`VACUUM FULL` is deliberately not part of the procedure because it takes an
exclusive table lock. If disk space must be returned to the host, schedule
`pg_repack` separately.

## Production application configuration

Apply production migration `0135_external_short_link_sync.sql`, then configure
the production host with the external service origin and the same API token:

```dotenv
EXTERNAL_SHORTLINK_ENABLED=true
EXTERNAL_SHORTLINK_BASE_URL=https://jzbe.ir
EXTERNAL_SHORTLINK_API_TOKEN=the_same_strong_token
EXTERNAL_SHORTLINK_MAPPING_SYNC_INTERVAL=1m
EXTERNAL_SHORTLINK_CLICK_SYNC_INTERVAL=5m
EXTERNAL_SHORTLINK_MAPPING_BATCH_SIZE=500
EXTERNAL_SHORTLINK_MAPPING_PARALLELISM=4
EXTERNAL_SHORTLINK_CLICK_PAGE_SIZE=1000
```

The production server needs egress to the external host on `443`. Nginx allows
`/api/` only from the configured fixed egress address. Client-certificate
settings on the production client require a separately configured Nginx mTLS
policy and are not enabled by this deployment script.
Never expose the external PostgreSQL port or its API token to the public
internet.

## Failure drills and monitoring

Before a real cutover, use a non-production node to test a cache-hot redirect,
then stop PostgreSQL. Confirm the redirect still succeeds, pending clicks increase,
and the backlog drains after PostgreSQL restarts. Also test a
mapping conflict and multi-page click import.

Alert on redirect 5xx/unknown-code rates and latency; PostgreSQL failures;
mapping upload failure; click import staleness; PostgreSQL disk/inodes; TLS
expiry; and endpoint availability from the actual target networks. Also alert on
`external_shortlink_default_partition_backlog` (clicks are landing in the default
partition, so the partition window is behind and retention cannot drop them) and
on any increase of `external_shortlink_click_store_fault_total`, whose `reason`
label names a deployment fault rather than a transient database problem:
`missing_partition` (apply the deployment schema) or `permission_denied` (run the
partition maintenance unit or deploy to reconcile grants). Both are logged with
the action to take. A single standalone VM remains a single failure domain;
introduce a second node only with separate click sources or click-ID namespaces.

The service logs mapping lookup errors and batch flush failures. Monitor pending
clicks and drops alongside redirect latency, since visitors can receive successful
redirects while analytics is delayed.

Use `sudo ./scripts/deploy-debian-12.sh logs --since "2 hours ago"` to inspect
the service plus partition and disk-guard units. For PostgreSQL internals, use
`sudo docker compose -f /opt/external-shortlink/app/deploy/postgres.compose.yml logs postgres`.

## Automated short-link visits

Public short-link requests still resolve mappings and record clicks. Explicit
bot/tool/preview User-Agents (the same tokens as Go reporting), or client IPv4
addresses in `66.102.0.0/16`, `66.249.0.0/16`, `74.125.0.0/16`, or
`192.178.0.0/16`, receive HTTP 200 with an empty body and no `Location`. This
prevents matched preview clients from fetching the destination. Other clients
receive the usual HTTP 302. Desktop Linux Chrome alone and test-link status do
not suppress redirects. All public short-link responses use `Cache-Control:
no-store`; unknown mappings and failures retain their existing status codes.
Classification uses the existing forwarded-client IP handling and is heuristic,
not verified bot identity.

Monitor `external_shortlink_suppressed_bot_redirects_total` alongside redirect
status metrics. For deployment smoke tests, use an explicit browser User-Agent
for human redirects: the default curl User-Agent is intentionally suppressed.
Deploy with the existing standalone deployment workflow; roll back the binary
if ordinary browser redirects regress. Bot clicks remain available to the
existing synchronization and reporting pipeline.

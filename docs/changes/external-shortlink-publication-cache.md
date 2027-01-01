# Warm external redirects for the first 24 hours

The redirect service warms recent publications in indexed pages at startup and after database recovery. It serves HTTP during warmup, reports readiness after preload, and shares concurrent misses by short code. The window starts at the first external insert. Cache pressure can evict mappings early.

Upgrade the dedicated host to at least 6 GB before deploying. The service gets a 3 GiB ceiling, including the mapping cache and click queue. PostgreSQL gets 2 GiB. The deployment applies a concurrent publication index and may recreate the PostgreSQL container. Check customized cache limits, readiness, cache utilization and eviction counters after rollout.

The schema adds a metadata revision to each link. Updates increment it only when mutable fields change. Delayed responses cannot replace a higher cached revision. Older links can be reused for up to 60 seconds in a separate 16 MiB cache to isolate their traffic from recent publications.

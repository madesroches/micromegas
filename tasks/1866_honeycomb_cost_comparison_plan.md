# Honeycomb Cost Comparison Page Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1866

## Overview

Add a seventh per-vendor pricing page, `mkdocs/docs/cost-comparisons/honeycomb.md`, built on
the same template, reference workload and methodology as the six pages from #1685 (Datadog,
Dynatrace, Elastic, Grafana Cloud, New Relic, Splunk). Then add Honeycomb everywhere the vendor
set is listed. Honeycomb bills per event, unlike the per-GB and per-host vendors already
covered. It also has real capabilities Micromegas lacks. So unlike the other pages, this one adds
a feature-comparison section that states the gaps plainly, next to the cost figures.

## Current State

- `mkdocs/docs/cost-comparisons/{datadog,dynatrace,elastic,grafana,newrelic,splunk}.md` share
  this skeleton: front matter `title:` / `description:`, an H1 `<Vendor> Pricing vs. Micromegas`,
  a lead paragraph, an italic "Rates verified … Estimates, not quotes" line,
  `## <Vendor> pricing on the reference workload`, `## What's included and what's billed
  separately`, `## Cost comparison` (a two-row table plus a ratio row), `## Qualitative
  differences` and `## Sources`, which ends with "Back to all SaaS vendor comparisons". The
  template is defined in `tasks/completed/1685_saas_vendor_pages_plan.md` § Shared page template.
- `mkdocs/docs/when-to-use/saas-vendors.md` is the hub:
  - The front matter `description:` (line 2), the intro (line 7, "six commercial vendors") and
    the TL;DR (line 9) list or count the vendors.
  - The "At a glance" table (lines 17–24) has one row per vendor, in alphabetical order. The
    columns are Vendor, Priced on, Logs + metrics, With traces, and vs. Micromegas ~$1,100.
  - The note below it (line 26) gives the verification month.
  - The reference workload (§ Reference Workload) gives ~9.6B log entries, ~138B metric points
    and ~300B spans per month (~535B CPU trace events at ~1.8 events/span), ~100 users and
    ~400 hosts. The Micromegas figure is ~$1,100/month.
- `mkdocs/mkdocs.yml` lines 108–115: the `vs. SaaS Vendors` nav section, alphabetical.
- `welcome/public/llms.txt` lines 71–77 link each vendor page with a one-line gloss of its
  headline figures. That list is not alphabetical.
- `README.md` line 60 says "compared with six SaaS vendors".
- `mkdocs/docs/when-to-use/index.md` line 182 lists the six vendor names. Its "Limits" section
  already names several of the gaps the issue lists.
- `build/check_docs_site.py` check 6 requires every on-site `llms.txt` link to resolve. The
  docs build runs with `strict: true` and `validation: anchors: warn`.

## Pricing (verified 2026-12-17)

Sources: honeycomb.io/pricing,
docs.honeycomb.io/get-started/honeycomb/2026-pro-plan-changes,
docs.honeycomb.io/get-started/manage-costs/how-honeycomb-calculates-usage.

- **Unit.** Every span, log line and events-based metric is one event. Span events and links
  (`SpanEvent`/`Link`) count as events too. Time-series metric data points are billed
  separately as "data points per month", counted per observation and not per series.
- **Pro, since 2026-07-01:** $3.00 per million events, against $1.30 on legacy plans, which have
  a grace period ending 2026-12-31. There are four tiers, starting at $150/month for 50M events
  and topping out at 750M events/month. Each tier includes 5 metric data points per event
  (250M to 3.75B). Seats and querying are unlimited.
- **Enterprise:** above 750M events/month. Annual commitment with a base allowance of 10B
  events/year, priced by sales, and "volume discounts available". Enterprise is exempt from
  throttling; overage handling depends on the order form.
- **Free:** 20M events and 100M metric data points per month.
- **Retention:** events and logs 60 days (fixed); time-series metrics 13 months by default. The
  path past 60 days is an Enterprise add-on that rehydrates archived data from the customer's own S3.
- **Other:** Telemetry Pipeline from $0.10/GB; Private Cloud (AWS only; Honeycomb-managed or
  self-managed, single- or multi-tenant, optionally in the customer's own AWS account) is an
  Enterprise option.
- Pricing is per event, not per byte, so the measured billing sizes don't apply. Only event and
  data-point counts are used, as the shared methodology requires.

## Estimate on the reference workload

All figures are extrapolations of the Pro list rate. The workload is ~37× (logs + metrics) to ~413× (with traces) the Pro ceiling, so a
real deployment would be an Enterprise contract at an unpublished price. The page states this in
the lead and next to every total.

- **Logs:** `9,606M events × $3.00/M = ~$28,818/month`.
- **Metrics:** no per-data-point rate is published; data points come only as a tier allotment
  of 5 per event. Pro tiers are sized on both allotments, so a team needs the tier whose event
  *or* data-point allotment covers its usage, whichever is larger. Metrics are therefore priced
  as event-equivalents: `138,000M points / 5 = 27,600M` event-equivalents.
- **Logs + metrics:** `max(9,606M events, 27,600M) × $3.00/M = ~$82,800/month`, **~75×**.
  - Metric volume drives this figure: it buys enough capacity to cover the logs as well.
  - Logs alone would be ~$28,800 (~26×). The page shows that line so the reader can see what
    each signal costs.
- **With traces:**
  - Events are `9,606M + 300,500M = 310,106M`.
  - The included data points (`310,106M × 5 ≈ 1.55T`) cover the 138B metric points, so metrics
    add nothing: `310,106M × $3.00/M = ~$930,318/month`, or ~$930,300, **~846×**.
  - Span events and links would add to this; the reference workload doesn't measure them.
- **Retention.** Honeycomb keeps events 60 days, against the reference workload's 90. Label the
  figures "60-day event retention", as the Datadog, Grafana and New Relic figures are labelled
  "30-day".

## Design

### New page `mkdocs/docs/cost-comparisons/honeycomb.md`

Follow the shared template exactly, with one addition: a `## Feature comparison` section placed
between `## Cost comparison` and `## Qualitative differences`.

- **Front matter.**
  - `title: Honeycomb Pricing and Cost Breakdown vs. Micromegas`
  - `description:` a single line in the style of the other pages: "Honeycomb pricing explained
    ($3.00 per million events on Pro, Enterprise above 750M events/month) and applied to a
    measured production workload, ~$82,800/month for logs and metrics and ~$930,300/month with
    traces at the extrapolated Pro rate, vs. ~$1,100 for self-hosted Micromegas. Rates verified
    December 2026."
- **Lead.**
  - What Honeycomb bills on: events, plus metric data points included per event.
  - The two headline figures and their ratios.
  - That both figures are far above the Pro ceiling, so they extrapolate a list rate, and real
    pricing would be an Enterprise contract.
  - The standard links to the reference workload, the methodology and The Challenge of Traces.
- `*Rates verified December 2026. Estimates, not quotes — confirm current rates at
  [honeycomb.io/pricing](https://www.honeycomb.io/pricing).*`
- **`## Honeycomb pricing on the reference workload`.** The arithmetic from **Estimate on the
  reference workload** as bullets with subtotals, in the Datadog page's style. Include:
  - the max() rule for metrics, in one sentence;
  - the logs-only line;
  - the with-traces paragraph;
  - the span-events-and-links note;
  - the legacy $1.30 rate and its 2026-12-31 grace period, in one sentence.
- **`## What's included and what's billed separately`.**
  - Included: unlimited seats and querying; metric data points at 5 per event; 60-day event and
    13-month metric retention (by default).
  - Plan limits: the Pro tier range, Free plan limits and the Enterprise base allowance.
  - Billed separately: Telemetry Pipeline (from $0.10/GB) and Enterprise add-ons, including
    archive rehydration from your own S3, the path past 60 days (unpublished price).
  - Traces: every span is an event, priced in the with-traces figure.
- **`## Cost comparison`.** The standard three-row table: logs + metrics ~$82,800 (60-day event
  retention); with traces ~$930,300 (60-day, Pro rate extrapolated); ratio ~75× / ~846×.
- **`## Feature comparison`.** Condense the issue's research into four short subsections. Name
  each feature with its Micromegas status in one line. Keep sentences plain and avoid
  restating the cost figures.
  - *Honeycomb has, Micromegas doesn't*:
    - a table of the issue's 16 rows (BubbleUp, Anomaly Detection, Triggers, SLOs, Service
      Map, Canvas/Hexie/Goal Agents, AI tool connectors, Slack app, Frontend observability,
      Markers, Team query history UI, Live tail, Refinery, Telemetry Pipeline,
      Kubernetes/eBPF/CI-CD, Terraform provider);
    - Micromegas cells link to the existing docs pages the issue cites (`../grafana/index.md`,
      `../admin/mcp.md`, `../query-guide/query-audit-log.md`) with relative links, so `--strict`
      validates them. The Terraform row links view sets to `../admin/views-as-code.md` and
      screens to `../web-app/notebooks/screens-as-code.md`.
  - *Micromegas has a partial version*: bullets for cross-service tracing, heatmaps, comparing
    time ranges, freshness, OTLP over HTTP only, GDPR deletion, and SSO/tenancy. Link
    `../otlp/index.md`.
  - *Comes from being a vendor*: compliance, support and training, nothing to operate, free tier and ready-made dashboards.
  - *Where Micromegas is ahead*: full SQL with joins across signals, high volume with no
    sampling, high-frequency CPU tracing for games and native code, notebooks/Perfetto/3D map
    cells, retention bounded by object-storage cost, Apache-2.0 with no paid tier.
  - A closing paragraph, from the issue's suggested framing, says which gaps:
    - need real design work: cross-service traces, and data fresh within seconds;
    - could be built on what exists: BubbleUp-style comparison, alerts and SLOs, markers, a
      service map, live tail;
    - are out of scope by philosophy: a sampling proxy and a managed pipeline;
    - are large separate investments: browser and mobile RUM, and an in-app AI agent.
    It links `../when-to-use/index.md` for the general limits.
- **`## Qualitative differences`.** Bullets in the other pages' style:
  - Cost driver: the per-event model, with sampling (Refinery) expected at scale, against
    Micromegas's always-on, cheap events and on-demand ETL.
  - Platform philosophy: exploratory debugging of high-cardinality data (BubbleUp, heatmaps,
    SLOs) and AI features, against a SQL lakehouse.
  - User access: unlimited seats on both sides, so seats are no differentiator.
  - Control and data ownership: Private Cloud, an Enterprise option on AWS, can run in your own
    AWS account, Honeycomb-managed or self-managed, which narrows the gap.
- **`## Sources`.** Exactly four: honeycomb.io/pricing (plans and comparison table),
  docs.honeycomb.io/get-started/honeycomb/2026-pro-plan-changes,
  docs.honeycomb.io/get-started/manage-costs/how-honeycomb-calculates-usage and
  honeycomb.io/platform/private-cloud; then "Back to all SaaS vendor comparisons".

### Hub `when-to-use/saas-vendors.md`

- At a glance: insert a Honeycomb row in alphabetical position, between Grafana Cloud and New
  Relic:
  `| [Honeycomb](../cost-comparisons/honeycomb.md) | Per million events (metric data points
  included per event) | ~$82,800 (60-day events, Pro rate extrapolated) | ~$930,300 (60-day, Pro rate extrapolated) | ~75× /
  ~846× |`
- The note under the table: "Rates verified October 2026" becomes "Rates verified October 2026
  (Honeycomb December 2026)". Add one clause saying the Honeycomb figures extrapolate the Pro
  list rate past its 750M-event ceiling.
- `description:` and the intro sentence: add Honeycomb to the vendor list; "six" becomes
  "seven".
- TL;DR:
  - "the six vendors" becomes "the seven vendors".
  - The logs + metrics range stays ~5.6× (Elastic) to ~82× (New Relic), since Honeycomb's
    ~75× falls inside it.
  - The with-traces range becomes ~48× (Elastic) to ~846× (Honeycomb, extrapolating its Pro rate
    past the 750M-event ceiling).
- `*Last reviewed: October 2026*` stays.

### Other listings

- `mkdocs/mkdocs.yml`: add `- Honeycomb: cost-comparisons/honeycomb.md` between Grafana Cloud
  and New Relic.
- `welcome/public/llms.txt`: append a line after the Grafana Cloud entry, in the same gloss
  style: `[vs. Honeycomb](https://micromegas.info/docs/cost-comparisons/honeycomb/):
  ~$82,800/month for logs and metrics (60-day event retention, Pro rate extrapolated),
  ~75× Micromegas; ~$930,300/month with traces (60-day, Pro rate extrapolated), ~846×`.
- `README.md` line 60: "six SaaS vendors" becomes "seven SaaS vendors".
- `mkdocs/docs/when-to-use/index.md` line 182: add Honeycomb to the vendor list and delete
  "rather than a feature list" from the sentence.

## Implementation Steps

1. Write `mkdocs/docs/cost-comparisons/honeycomb.md` per **Design**. Use the figures in
   **Estimate on the reference workload** as given.
2. Edit `mkdocs/docs/when-to-use/saas-vendors.md`: the At a glance row, the table note,
   `description:`, the intro and the TL;DR.
3. Edit `mkdocs/mkdocs.yml` (nav), `welcome/public/llms.txt`, `README.md` line 60 and
   `mkdocs/docs/when-to-use/index.md` line 182 (vendor list and the "rather than a feature list"
   wording).
4. Run `mkdocs build --strict` from `mkdocs/`. Grep the built
   `site/cost-comparisons/honeycomb/index.html`: its `<title>` must start with "Honeycomb Pricing
   and Cost Breakdown vs. Micromegas", and it must have a `<meta name="description">` tag.
5. Grep the docs for leftover "six" vendor counts (`rg -n -i "six (saas |commercial )?vendors"
   mkdocs/docs README.md welcome/public/llms.txt`). Expected: no hits.

## Files to Modify

- `mkdocs/docs/cost-comparisons/honeycomb.md` (new)
- `mkdocs/docs/when-to-use/saas-vendors.md`
- `mkdocs/mkdocs.yml`
- `welcome/public/llms.txt`
- `README.md`
- `mkdocs/docs/when-to-use/index.md`
- `CHANGELOG.md` (an Unreleased **Docs** entry; written by the `pr` stage)

## Documentation

This change is documentation; the pages to touch are listed in **Files to Modify**.

## Testing Strategy

No code changes, so no unit tests. `mkdocs build --strict` with anchor validation fails on
broken relative links and anchors, which covers the new page's links to the hub and to the
feature docs. The "Build Docs" CI job's check 6 (`python3 build/check_docs_site.py public_docs`)
covers the new `llms.txt` URL.

## Manual Verification

Rendered output has to be eyeballed:

1. `cd mkdocs && python serve.py`, then open
   `http://localhost:8765/docs/cost-comparisons/honeycomb/`. Expected: the feature table
   renders with no broken columns.

## Decisions

- Honeycomb's rates were verified on 2026-12-17 during design. The other six vendors keep their
  October 2026 verification.
- The headline uses the new $3.00 Pro rate, not the legacy $1.30 rate, which ends 2026-12-31.
- Metrics are priced as event-equivalents, `max(events, points/5)`, neither ignored nor summed.
- The linear Pro rate is extrapolated past 750M events rather than shown as n/a.
- The feature comparison lives on the pricing page, not a separate page.
- Web fact-check on 2026-12-17 corrected Private Cloud tenancy (single- or multi-tenant) and added the Enterprise archive-rehydration add-on as the path past 60-day retention; neither changes the figures.

## Open Questions

None.

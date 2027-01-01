# Logz.io Cost Comparison Page Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1881

## Overview

Add an eighth per-vendor pricing page, `mkdocs/docs/cost-comparisons/logzio.md`, built on the
same template, reference workload and methodology as the seven existing pages (Datadog,
Dynatrace, Elastic, Grafana Cloud, Honeycomb, New Relic, Splunk). Then add Logz.io everywhere
the vendor set is listed.

Logz.io bills three separately-priced products — per GB of logs ingested per day, per 1,000
time-series metrics per day, and per 1 million spans (or per GB of spans on its consumption
card) — with unlimited users. All three are linear published rates, so both headline figures
compute directly, with no extrapolation caveat. Logz.io also has real capabilities Micromegas
lacks (Cloud SIEM, an in-app AI agent, native alerting, drop filters, warmer/colder storage
tiers, Kubernetes views), so the page carries a feature-comparison section like the Honeycomb
page's.

## Current State

- The seven vendor pages in `mkdocs/docs/cost-comparisons/` share one skeleton: front matter
  `title:` / `description:`, H1 `<Vendor> Pricing vs. Micromegas`, a lead paragraph, an italic
  "Rates verified … Estimates, not quotes" line, `## <Vendor> pricing on the reference
  workload`, `## What's included and what's billed separately`, `## Cost comparison` (two rows
  plus a ratio row), `## Qualitative differences` and `## Sources`, which ends with "Back to
  all SaaS vendor comparisons". `honeycomb.md` inserts a `## Feature comparison` section
  between `## Cost comparison` and `## Qualitative differences`.
- `mkdocs/docs/when-to-use/saas-vendors.md` is the hub:
  - line 2 front matter `description:` names seven vendors;
  - line 7 (intro) says "seven commercial vendors";
  - line 9 (TL;DR) says "the seven vendors" twice and quotes the logs+metrics range
    (~5.6× Elastic to ~82× New Relic) and the with-traces range (~48× Elastic to ~846×
    Honeycomb);
  - lines 17–25 the "At a glance" table, alphabetical, columns Vendor, Priced on, Logs +
    metrics, With traces, vs. Micromegas ~$1,100;
  - line 27 the note below it gives the verification months;
  - `## Reference Workload` gives ~9.6B log entries (~8.3 TB, ~275 GB/day), ~138B metric
    points (~130 TB), ~300B spans (~316 TB), ~1M custom metric series, ~100 users, ~400
    hosts; the Micromegas figure is ~$1,100/month.
- `mkdocs/mkdocs.yml` lines 108–116: the `vs. SaaS Vendors` nav section, alphabetical.
- `welcome/public/llms.txt` lines 71–77 link each vendor page with a one-line gloss; the list
  is not alphabetical.
- `README.md` line 60 says "seven SaaS vendors".
- `mkdocs/docs/when-to-use/index.md` line 182 lists the seven vendor names.
- `mkdocs/docs/when-to-use/saas-vendors.md` line 11 keeps "*Last reviewed: October 2026*"
  even after the Honeycomb page was added in December 2026, so the date tracks the Micromegas
  figure and workload, not vendor-page edits.
- `build/check_docs_site.py` check 6 requires every on-site `llms.txt` link to resolve.

## Pricing (verified 2027-01-01)

Sources: logz.io/pricing (both the Subscription and Consumption cards, the plan-details
comparison and the FAQs), logz.io/consumption-based-pricing-aws-faq,
logz.io/platform/features/multi-tiered-storage, logz.io/platform/cloud-siem.

- **Log Management.** $0.92 per ingested GB, per day, with 7 days of retention included. Both
  cards show the same $0.92.
- **Retention beyond 7 days** (published on the Consumption card, per ingested GB per
  additional day): Hot Retention Extension $0.03, Warm Retention Extension $0.015, Cold
  Retention $0.001. The AWS consumption FAQ breaks the $0.92 into $0.10 ingestion + $0.82 for
  7 days of hot index, and quotes $0.21 for 7 more days of hot retention, which is the
  $0.03/day rate.
- **Infrastructure Monitoring.** $0.40 per 1,000 time-series metrics, per day, 18 months
  retention, 6 data points per minute per series included; custom and system metrics are
  priced the same. The Consumption card's rate is $0.20 per 1,000 series per day (50% off,
  new metrics pricing from 2026-10-01 for new consumption plans only).
- **Distributed Tracing.** Subscription: $0.16 per 1 million spans, per day, 10 days
  retention. Consumption: $0.30 per ingested GB, per day, 10 days retention (68% off the
  previous $0.92, from 2026-11-01 for new consumption plans only). No retention extension is
  published for traces.
- **Users.** Unlimited on both log management and tracing; the ~100 reference users cost
  nothing.
- **Other.** Billed annually, or monthly at 1.2× the annual price. Overages are billed on
  demand at 1.4× the subscription rate. Volume discounts and multi-region hosting are
  negotiated. Prices are AWS us-east. 14-day free trial. Agentic Observability is billed at
  $10 per 1M tokens or per AI agent workflow/invocation.
- **Tiers.** The pricing page no longer sells daily-volume tiers with 7/30/90-day retention
  (as the issue assumed); the plan choice is Subscription or Consumption on the three
  products. Retention is configured by buying extensions at the rates above.

## Estimate on the reference workload

Measured billing sizes are used for the per-GB charges (8,261 GB/month of logs, 315,837
GB/month of spans); counts are used for the per-series and per-span charges (1M series,
300.5B spans/month).

- **Logs (7-day retention included):** `8,261 GB × $0.92/GB` = **~$7,600/month**.
- **Logs at the reference workload's 90 days:** 83 additional days.
  - Cold: `8,261 GB × 83 × $0.001` = ~$686 → **~$8,300/month**
  - Warm: `8,261 GB × 83 × $0.015` = ~$10,285 → **~$17,900/month**
  - Hot: `8,261 GB × 83 × $0.03` = ~$20,570 → **~$28,170/month**
- **Metrics:** `1,000,000 series ÷ 1,000 × $0.40/day × 30 days` = **~$12,000/month**
  ($0.20 on the consumption card: ~$6,000/month). The workload's ~3.19M points per minute is
  inside the 6 DPM allowance of 1M series, so no extra series are needed.
- **Logs + metrics:** **~$20,300/month** using 7 days hot + 83 days cold for logs and the
  subscription metrics rate, **~18×** the Micromegas figure.
  - Alternatives the page shows: 90-day warm logs ~$29,900 (~27×), 90-day hot logs ~$40,200
    (~37×), 7-day logs ~$19,600 (~18×).
- **Traces (10-day retention, fixed):** `300,500 million spans × $0.16/million` =
  **~$48,080/month**. On the consumption card's per-GB rate: `315,837 GB × $0.30/GB` =
  ~$94,750/month.
- **With traces:** **~$68,400/month** (cold-tier 90-day logs, subscription metrics and
  per-span traces), **~62×**.

## Design

### New page `mkdocs/docs/cost-comparisons/logzio.md`

Follow the shared template exactly, with the Honeycomb page's addition of a
`## Feature comparison` section between `## Cost comparison` and `## Qualitative
differences`.

- **Front matter.**
  - `title: Logz.io Pricing and Cost Breakdown vs. Micromegas`
  - `description:` one line in the other pages' style: "Logz.io pricing explained ($0.92 per GB
    ingested per day, $0.40 per 1,000 metric series per day, $0.16 per million spans per day)
    and applied to a measured production workload, ~$20,300/month for logs and metrics
    (90-day logs: 7 days hot plus cold-tier retention) and ~$68,400/month with traces (10-day
    trace retention), vs. ~$1,100 for self-hosted Micromegas. Rates verified January 2027."
- **Lead.** What Logz.io bills on: three separately-priced products (logs per GB ingested per
  day, metrics per 1,000 time-series per day, traces per million spans per day), unlimited
  users, retention bought per GB per additional day. The two headline figures and their
  ratios, with the retention labels. The standard links to the reference workload, the
  methodology and The Challenge of Traces.
- `*Rates verified January 2027. Estimates, not quotes — confirm current rates at
  [logz.io/pricing](https://logz.io/pricing/).*`
- **`## Logz.io pricing on the reference workload`.** The arithmetic from **Estimate on the
  reference workload** as bullets with subtotals, in the Elastic page's style:
  - logs at the included 7 days, then the 90-day retention row with the cold, warm and hot
    extension rates, stating that the headline uses cold (the cheapest published tier, basic
    search with re-ingestion to hot) and that the extension rates are published on the
    consumption card while the $0.92 base rate is the same on both cards;
  - metrics as `series ÷ 1,000 × rate × 30 days`, with the 6 DPM allowance satisfied;
  - users: unlimited, no charge;
  - the with-traces paragraph, labelling 10-day trace retention as fixed because no extension
    is published.
- **`## What's included and what's billed separately`.**
  - Included: unlimited users; 7 days hot log retention; 18 months metric retention with 6
    DPM per series; 10 days trace retention; 14-day free trial.
  - Plan choice: Subscription (billed annually, or monthly at 1.2×) or Consumption (metered
    per unit, AWS Marketplace). Both cards' rates for the three products, in one sentence,
    with the consumption-variant totals: ~$14,300/month for logs and metrics at the $0.20
    metrics rate, and ~$109,000/month with traces at $0.30/GB/day.
  - Billed separately: retention extensions beyond 7 days at the per-GB per-day rates;
    overages at 1.4× the subscription rate; volume discounts by negotiation; prices are AWS
    us-east and other regions cost more.
  - Traces: priced per span on the subscription card and per GB on the consumption card;
    priced in the with-traces figure above, not in the logs-and-metrics estimate.
- **`## Cost comparison`.** The standard three-row table:

  | Category | Micromegas | Logz.io |
  | :--- | :--- | :--- |
  | **Logs + metrics** | ~$1,100/month (includes all traces) | ~$20,300/month (90-day logs: 7 days hot + 83 days cold) |
  | **With traces** | ~$1,100/month | ~$68,400/month (10-day trace retention) |
  | **Ratio** | **1×** | **~18× / ~62×** |

  One sentence underneath for the warm and hot alternatives (~27× and ~37× for logs and
  metrics).
- **`## Feature comparison`.** Four short subsections, in the Honeycomb page's shape, stating
  each gap in one line with the Micromegas status.
  - *Logz.io has, Micromegas doesn't*: a table with rows for Cloud SIEM; the in-app AI agent
    and RCA (OrionIQ, billed per token or per invocation); alerting (alert rules and
    conditions, Alert Manager, log alerts, notification endpoints); Drop Filters and the Data
    Optimization Hub; LogMetrics (log-to-metric conversion); warm and cold tiers with Archive
    & Restore; Kubernetes 360, App 360 and the service map; 300+ integrations and the managed
    Telemetry Collector; the OpenSearch Dashboards features (live tail, saved searches, log
    patterns, exceptions); PromQL querying and visualizations for metrics; SAML SSO, RBAC and
    the compliance certifications. Micromegas cells link the existing docs pages with
    relative links (`../grafana/index.md`, `../admin/mcp.md`,
    `../web-app/notebooks/screens-as-code.md`, `../admin/authorization.md`), so `--strict`
    validates them.
  - *Micromegas has a partial version*: alerting (Grafana plugin), access control (OIDC plus
    audience-based access control and groups, no SAML or roles), tracing UI (per-process
    trace views and flame graphs, no APM service map or trace comparison), log retention
    (object storage with per-tag retention, no tier pricing or restore workflow), dashboards
    (the web app and Grafana plugin, no OpenSearch UI).
  - *Comes from being a vendor*: 24/7 support and a customer success engineer, compliance
    certifications and a trust center, nothing to operate, a 14-day free trial and ready-made
    dashboards.
  - *Where Micromegas is ahead*: full SQL over logs, metrics and traces with joins, instead of
    OpenSearch and PromQL; very high volume with no sampling; high-frequency CPU tracing for
    games and native code and the Unreal plugin; notebooks with Perfetto export, 3D map cells
    and in-browser DataFusion; retention bounded only by object-storage cost; Apache-2.0, no
    paid tier, data in your own cloud account.
  - A closing paragraph on what each gap would take: Cloud SIEM and an investigation agent are
    large separate investments; alerting, drop filters, LogMetrics and a service map could be
    built on what exists; SAML and roles are additive to the existing OIDC and audience-based
    access control; tiered storage is out of scope by philosophy, since raw data is already
    kept in the cheapest tier and materialized on demand. It links
    `../when-to-use/index.md` for the general limits.
- **`## Qualitative differences`.** Bullets in the other pages' style:
  - Cost driver: three meters on three rate cards, with retention past 7 days priced per GB
    per day (90-day hot retention is ~3.4× the 7-day rate), against Micromegas's single
    infrastructure bill.
  - Platform philosophy: an OpenSearch-based SaaS with curated dashboards, cost-optimization
    tooling and AI agents, against a SQL lakehouse.
  - User access: unlimited seats on both sides, so seats are no differentiator.
  - Control and data ownership: SaaS on AWS with other regions priced on request, against
    self-hosted Apache-2.0 in your own account.
- **`## Sources`.** logz.io/pricing, logz.io/consumption-based-pricing-aws-faq,
  logz.io/platform/features/multi-tiered-storage, logz.io/platform/cloud-siem; then "Back to
  all SaaS vendor comparisons".

### Hub `when-to-use/saas-vendors.md`

- At a glance: insert a Logz.io row in alphabetical position, between Honeycomb and New Relic:
  `| [Logz.io](../cost-comparisons/logzio.md) | Per GB ingested, per 1,000 time-series metrics,
  per million spans | ~$20,300 (90-day logs: 7 days hot + cold-tier retention) | ~$68,400
  (10-day traces) | ~18× / ~62× |`
- The note under the table: "Rates verified October 2026 (Honeycomb December 2026)" becomes
  "Rates verified October 2026 (Honeycomb December 2026, Logz.io January 2027)". Add one
  sentence: the Logz.io figures use the subscription rates, with 90-day logs priced as 7 days
  hot plus the published cold-tier extension, and traces at 10-day retention, which Logz.io
  does not extend.
- `description:` and the intro sentence: add Logz.io; "seven" becomes "eight" in both places.
- TL;DR: "the seven vendors" becomes "the eight vendors". Both ranges are unchanged — Logz.io
  (~18× / ~62×) falls inside ~5.6×–82× and ~48×–846×.
- `*Last reviewed: October 2026*` stays.

### Other listings

- `mkdocs/mkdocs.yml`: add `- Logz.io: cost-comparisons/logzio.md` between Honeycomb and New
  Relic.
- `welcome/public/llms.txt`: add an entry after the Honeycomb line, in the same gloss style:
  `[vs. Logz.io](https://micromegas.info/docs/cost-comparisons/logzio/): ~$20,300/month for
  logs and metrics (90-day logs: 7 days hot plus cold-tier retention), ~18× Micromegas;
  ~$68,400/month with traces (10-day trace retention), ~62×`.
- `README.md` line 60: "seven SaaS vendors" becomes "eight SaaS vendors".
- `mkdocs/docs/when-to-use/index.md` line 182: add Logz.io between Honeycomb and New Relic.

## Implementation Steps

1. Write `mkdocs/docs/cost-comparisons/logzio.md` per **Design**, using the figures in
   **Estimate on the reference workload** as given.
2. Edit `mkdocs/docs/when-to-use/saas-vendors.md`: description, intro, TL;DR, the At a glance
   row and the note.
3. Edit `mkdocs/mkdocs.yml` (nav), `welcome/public/llms.txt`, `README.md` line 60 and
   `mkdocs/docs/when-to-use/index.md` line 182.
4. From `mkdocs/`, run `python build-docs.py` (strict build with anchor validation) and check
   it passes with no new warnings. Grep the built
   `site/cost-comparisons/logzio/index.html`: its `<title>` must start with "Logz.io Pricing
   and Cost Breakdown vs. Micromegas" and it must carry a `<meta name="description">` tag.
5. Grep for leftover "seven" vendor counts:
   `rg -n -i "seven (saas |commercial )?vendors" mkdocs/docs README.md welcome/public/llms.txt`
   — expected: no hits.
6. Run `python3 -m pytest build/test_check_docs_site.py` and, with the built site assembled as
   the publish workflow does, `python3 build/check_docs_site.py public_docs` (check 6 must see
   the new `llms.txt` URL resolve).

## Files to Modify

- `mkdocs/docs/cost-comparisons/logzio.md` (new)
- `mkdocs/docs/when-to-use/saas-vendors.md`
- `mkdocs/mkdocs.yml`
- `welcome/public/llms.txt`
- `README.md`
- `mkdocs/docs/when-to-use/index.md`
- `CHANGELOG.md` (an Unreleased **Docs** entry, written by the `pr` stage)

## Trade-offs

- **Headline log retention: 90 days via the cold tier** rather than 7 days (what Grafana and
  Datadog pages had to do, since they publish no extension rate). The methodology's 90-day
  reference is reachable with published Logz.io prices, so the headline reaches it, and cold
  is the cheapest published path, which favours the vendor. Warm and hot are shown next to it
  so the reader can price a hotter tier.
- **Subscription rates headline, consumption rates noted**: the subscription card is the one
  coherent list rate card covering all three signals; the consumption card's per-GB trace
  price ($0.30/GB/day) cannot be mixed with the per-span subscription price without making
  the estimate hard to reconstruct. Both variants' totals are stated in one sentence.
- **Feature comparison on the pricing page**, following the Honeycomb precedent, rather than
  a separate page or omission: Logz.io's gaps (SIEM, AI agent, alerting, tiered storage) are
  material to a reader choosing on cost.

## Documentation

This change is documentation; the pages to touch are listed in **Files to Modify**.

## Testing Strategy

No code changes, so no unit tests. The strict docs build with anchor validation covers the
new page's relative links, the nav entry and the front matter; CI's publish workflow runs the
full built-site checks, including check 6 over `llms.txt`. The arithmetic is checked by hand
against the plan's figures above as part of writing the page.

## Manual Verification

Rendered output has to be eyeballed:

1. `cd mkdocs && python serve.py`, then open
   `http://localhost:8765/docs/cost-comparisons/logzio/`. Expected: the pricing bullets, the
   cost comparison, the feature table and the Sources links render, and the at-a-glance row
   on `when-to-use/saas-vendors/` sits between Honeycomb and New Relic. The markdown tables
   and indented lists are not validated by the build, so breakage there is only visible in a
   browser.

## Decisions

- The issue's plan-tier framing (7/30/90-day tiers) is out of date: the pricing page now sells
  Subscription and Consumption cards for Log Management, Infrastructure Monitoring and
  Distributed Tracing, with retention extensions priced per GB per day, so the page is built
  on those.
- Rates verified 2027-01-01; the page states January 2027.
- 90-day logs are priced as 7 days hot (included in the $0.92/GB/day rate) plus 83 days in
  the Cold Tier at $0.001/GB/day; warm and hot alternatives are given alongside.
- Traces are priced at the subscription per-span rate ($0.16 per million spans per day) with
  10-day retention, which Logz.io does not extend; the consumption per-GB rate
  ($0.30/GB/day) is noted, not used in the headline.
- Users cost nothing (unlimited seats), so the ~100 reference users do not appear in the
  estimate.
- The hub's "*Last reviewed: October 2026*" line is left alone, matching the Honeycomb
  precedent: the date tracks the Micromegas figure and workload, not vendor-page edits.

## Open Questions

None.

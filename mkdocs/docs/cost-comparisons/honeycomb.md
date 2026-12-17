---
title: Honeycomb Pricing and Cost Breakdown vs. Micromegas
description: Honeycomb pricing explained ($3.00 per million events on Pro, Enterprise above 750M events/month) and applied to a measured production workload, ~$82,800/month for logs and metrics and ~$930,300/month with traces at the extrapolated Pro rate, vs. ~$1,100 for self-hosted Micromegas. Rates verified December 2026.
---

# Honeycomb Pricing vs. Micromegas

Honeycomb bills per event: every span, log line and events-based metric is one event, and time-series metric data points are included at 5 per event. On the reference workload the estimate is ~$82,800/month for logs and metrics with 60-day event retention, about 75× the Micromegas figure. The with-traces figure adds the reference span volume and comes to ~$930,300/month, about 846×. Both figures are far above the 750M events/month ceiling of the Pro plan, so they extrapolate the Pro list rate; a real deployment at this volume would be an Enterprise contract at an unpublished price. This page uses the shared [reference workload](../when-to-use/saas-vendors.md#reference-workload) and [methodology](../when-to-use/saas-vendors.md#methodology); see [The Challenge of Traces](../when-to-use/saas-vendors.md#the-challenge-of-traces) for how traces are priced.

*Rates verified December 2026. Estimates, not quotes — confirm current rates at [honeycomb.io/pricing](https://www.honeycomb.io/pricing).*

## Honeycomb pricing on the reference workload

Pro costs $3.00 per million events. Honeycomb publishes no per-data-point rate: metric data points come only as an allotment of 5 per event in each tier. A tier has to cover the larger of the event count and the data-point count divided by 5, so metrics are priced as event-equivalents.

*   **Logs:**
    *   `9,606 million events/month × $3.00/million = ~$28,818/month`
    *   **Subtotal:** **~$28,818/month**

*   **Metrics (as event-equivalents):**
    *   `138,000 million points / 5 = 27,600 million` event-equivalents

*   **Total Estimated Monthly Cost (Logs & Metrics):** `max(9,606 million, 27,600 million) × $3.00/million` = **~$82,800/month**

Metric volume drives this figure: the capacity needed to cover the metric data points also covers the logs. Logs alone would be ~$28,800/month, about 26×.

**With traces: ~$930,300/month.** The span volume is ~300 billion spans per month.

*   **Events:** `9,606 million logs + 300,500 million spans = 310,106 million events`
*   **Included data points:** `310,106 million × 5 ≈ 1.55 trillion`, which covers the 138 billion metric points, so metrics add nothing
*   **Total:** `310,106 million × $3.00/million` = **~$930,318/month**, or ~$930,300

Span events and links count as events too. The reference workload doesn't measure them, so they would add to this figure.

Legacy plans paid $1.30 per million events and have a grace period ending 2026-12-31. The headline uses the $3.00 Pro rate.

## What's included and what's billed separately

*   **Included:** unlimited seats and querying, metric data points at 5 per event, 60-day event and log retention, and 13-month time-series metric retention by default.
*   **Plan limits:** Pro has four tiers, from $150/month for 50M events up to 750M events per month. Free is limited to 20M events and 100M metric data points per month. Enterprise starts from a base allowance of 10B events per year, on an annual commitment priced by sales.
*   **Billed separately:** Telemetry Pipeline (from $0.10/GB) and Enterprise add-ons, including rehydrating archived data from your own S3, which is the path past 60-day retention (unpublished price).
*   **Traces:** every span is an event. Spans are priced in the with-traces figure above and are not in the logs-and-metrics estimate.

## Cost comparison

| Category | Micromegas | Honeycomb |
| :--- | :--- | :--- |
| **Logs + metrics** | ~$1,100/month (includes all traces) | ~$82,800/month (60-day event retention, Pro rate extrapolated) |
| **With traces** | ~$1,100/month | ~$930,300/month (60-day, Pro rate extrapolated) |
| **Ratio** | **1×** | **~75× / ~846×** |

## Feature comparison

Honeycomb is a query and debugging product with capabilities Micromegas lacks. The gaps are listed here next to the cost figures.

### Honeycomb has, Micromegas doesn't

| Honeycomb feature | What it does | Micromegas today |
| :--- | :--- | :--- |
| BubbleUp | Select outlier events on a chart and it ranks every attribute by how the selection differs from the baseline | Absent; comparison SQL is written by hand |
| Anomaly Detection | Learns a baseline per service for error rate and for whether the service is reporting at all; notifies Slack, PagerDuty, email or webhooks, no thresholds to set | Absent |
| Triggers | Alert on any query result; notify PagerDuty, Slack, Teams, webhooks or email | No alert engine; alerting goes through the [Grafana plugin](../grafana/index.md) |
| SLOs | Error budgets, burn-rate alerts, historical health, SLO reporting API | Absent (could be approximated with SQL plus Grafana) |
| Service Map | Dependency graph built from traces | Absent |
| Canvas, Hexie and Goal Agents | In-app AI that answers plain-language questions and investigates alerts on its own; agents run on a schedule and keep a memory across investigations | [MCP server](../admin/mcp.md) so outside agents can query; no in-app assistant, auto-investigation or scheduled agents |
| AI tool connectors | The agent reads and acts on GitHub, Linear, Jira, LaunchDarkly, Sentry, incident.io, Notion and others | Absent |
| Slack app | Ask questions in Slack and get answers from your data | Absent |
| Frontend observability | Web, iOS, Android and React Native SDKs; Core Web Vitals; mobile metrics such as cold start and hangs; ready-made frontend dashboards | No browser or mobile SDK; game clients are covered by the Unreal plugin |
| Markers | Vertical chart annotations for deploys, incidents and feature-flag changes, created through an API or CLI | Absent; only horizontal threshold lines (`reference_lines`) |
| Team query history UI | Search every query teammates ran | A [query audit log](../query-guide/query-audit-log.md) exists, but no UI for browsing it |
| Refinery | Tail-based, dynamic sampling of whole traces before storage | No proxy; Micromegas deliberately stores everything instead |
| Telemetry Pipeline | Manages fleets of OTel collectors and routes data | Absent |
| Kubernetes, eBPF and CI/CD integrations | Cluster telemetry, eBPF collection, build pipeline traces | No Kubernetes integration, Helm chart or host agent; CloudWatch, Firehose, EventBridge and Redis integrations exist |
| Terraform provider | Manage triggers, SLOs and boards as code | [View sets](../admin/views-as-code.md) and [screens](../web-app/notebooks/screens-as-code.md) can be managed as code, but there is no Terraform provider |

### Micromegas has a partial version

*   **Distributed tracing across services:** `otel_spans` carries W3C trace and span IDs, but spans are processed per process, so a trace that crosses services needs one UNION per process (see [OTLP ingestion](../otlp/index.md)). Native Rust and Unreal spans are not propagated across processes. The trace UI is a flame graph or swimlane, not an APM-style waterfall.
*   **Heatmaps:** histogram UDFs, `bin_center` and color-scale UDFs exist, but there is no dedicated heatmap cell like Honeycomb's one-click latency heatmap.
*   **Comparing time ranges:** possible by hand with per-cell time ranges or SQL; Honeycomb has a one-click Time Comparison (compare to a previous time period) in the query time picker.
*   **Freshness:** data appears after the client flushes (every 60 s by default, 5 s in the quickstart) plus about 1 s of processing. Honeycomb data is queryable within seconds.
*   **OTLP:** Micromegas accepts OTLP over HTTP only; Honeycomb also accepts gRPC.
*   **GDPR deletion:** Micromegas has only time-based retention (`retention_days`, per-tag horizons); deleting a specific person's data is manual SQL.
*   **SSO and tenancy:** Micromegas supports OIDC providers such as Google, Entra ID and Okta, plus audience-based access control and groups. Honeycomb additionally offers SAML, separate environments and dataset restrictions.

### Comes from being a vendor

*   Compliance certifications and a trust center.
*   Enterprise support, onboarding services and Honeycomb Academy training.
*   Nothing to operate.
*   A free tier, a sandbox and ready-made dashboards for common setups.

### Where Micromegas is ahead

*   Full SQL (DataFusion over FlightSQL) with joins across logs, metrics and traces. Honeycomb has its own query builder and query math, but no general SQL.
*   Very high event volumes at low cost, with no sampling.
*   High-frequency CPU tracing for games and native code, including Unreal network tracing.
*   Notebooks with Perfetto export, 3D map cells, and DataFusion running in the browser.
*   Retention limited only by what you pay for object storage.
*   Apache-2.0 license, no paid tier.

The gaps differ in how hard they are to close. Cross-service traces and data fresh within seconds need real design work, because of the per-process processing model and the batching that trades freshness for low overhead. BubbleUp-style comparison, alerts and SLOs, markers and a service map could be built on what exists. A sampling proxy and a managed pipeline are out of scope by philosophy. Browser and mobile RUM and an in-app AI investigation agent are large separate investments. See [When to Use Micromegas](../when-to-use/index.md) for the general limits.

## Qualitative differences

*   **Cost Driver:** Honeycomb's cost is per event, so every log line and span adds to the bill, and sampling (Refinery) is expected at scale. Micromegas keeps every event, because storing events is cheap, and processes them on demand.

*   **Platform Philosophy:**
    *   **Honeycomb** is built for exploratory debugging of high-cardinality data (BubbleUp, heatmaps, SLOs) and adds AI features on top.
    *   **Micromegas** is a SQL lakehouse: one storage and query layer for all telemetry types, queried with general-purpose SQL.

*   **User Access:** both sides offer unlimited seats, so seats are no differentiator.

*   **Control & Data Ownership:** Micromegas keeps all data within your own cloud environment. Honeycomb's Private Cloud, an Enterprise option on AWS only, can run in your own AWS account, Honeycomb-managed or self-managed, single- or multi-tenant, which narrows the gap.

## Sources

[Honeycomb Pricing](https://www.honeycomb.io/pricing) (plans and comparison table), [Honeycomb 2026 Pro plan changes](https://docs.honeycomb.io/get-started/honeycomb/2026-pro-plan-changes), [How Honeycomb calculates usage](https://docs.honeycomb.io/get-started/manage-costs/how-honeycomb-calculates-usage), [Honeycomb Private Cloud](https://www.honeycomb.io/platform/private-cloud). Back to [all SaaS vendor comparisons](../when-to-use/saas-vendors.md#at-a-glance).

---
title: Logz.io Pricing and Cost Breakdown vs. Micromegas
description: "Logz.io pricing explained ($0.92 per GB ingested per day, $0.40 per 1,000 metric series per day, $0.16 per million spans per day) and applied to a measured production workload, ~$20,300/month for logs and metrics (90-day logs: 7 days hot plus cold-tier retention) and ~$68,400/month with traces (10-day trace retention), vs. ~$1,100 for self-hosted Micromegas. Rates verified January 2027."
---

# Logz.io Pricing vs. Micromegas

Logz.io bills three separately-priced products: logs per GB ingested per day, metrics per 1,000 time-series per day, and traces per million spans per day. Users are unlimited, and retention past the included period is bought per GB per additional day. On the reference workload the estimate is ~$20,300/month for logs and metrics with 90-day log retention (7 days hot plus 83 days in the cold tier), about 18× the Micromegas figure. The with-traces figure adds the reference span volume at 10-day trace retention and comes to ~$68,400/month, about 62×. This page uses the shared [reference workload](../when-to-use/saas-vendors.md#reference-workload) and [methodology](../when-to-use/saas-vendors.md#methodology); see [The Challenge of Traces](../when-to-use/saas-vendors.md#the-challenge-of-traces) for how traces are priced.

*Rates verified January 2027. Estimates, not quotes — confirm current rates at [logz.io/pricing](https://logz.io/pricing/).*

## Logz.io pricing on the reference workload

*   **Logs (7-day retention included):**
    *   Log Management is $0.92 per ingested GB per day, the same rate on both the Subscription and Consumption cards, and includes 7 days of hot retention.
    *   `8,261 GB × $0.92/GB = ~$7,600/month`
    *   **Subtotal:** **~$7,600/month**

*   **Logs at the reference workload's 90 days (83 additional days):**
    *   Retention extensions are published per ingested GB per additional day on the Consumption card: Cold $0.001, Warm $0.015, Hot $0.03. The headline uses the cold tier, the cheapest published tier, where search is basic and querying a cold day re-ingests it to hot.
    *   Cold tier: `8,261 GB × 83 days × $0.001/GB/day = ~$686/month`, for **~$8,300/month**
    *   Warm tier: `8,261 GB × 83 days × $0.015/GB/day = ~$10,285/month`, for **~$17,900/month**
    *   Hot tier: `8,261 GB × 83 days × $0.03/GB/day = ~$20,570/month`, for **~$28,170/month**

*   **Metrics:**
    *   Infrastructure Monitoring is $0.40 per 1,000 time-series metrics per day, with custom and system metrics priced the same and 18 months of retention included.
    *   `1,000,000 series ÷ 1,000 × $0.40/day × 30 days = ~$12,000/month`
    *   The reference workload's ~3.19 million metric points per minute sits inside the 6 data points per minute included per series, so no extra series are needed.
    *   **Subtotal:** **~$12,000/month** ($0.20 per 1,000 series per day on the Consumption card gives ~$6,000/month)

*   **Users:**
    *   Unlimited users on both log management and tracing, so the ~100 reference users cost nothing.

*   **Total Estimated Monthly Cost (Logs & Metrics, 90-day logs: 7 days hot + 83 days cold):** **~$20,300/month**

**With traces: ~$68,400/month.** The span volume is ~300.5 billion spans per month. Trace retention is 10 days and fixed, because Logz.io publishes no retention extension for traces.

*   **Spans (Subscription per-span rate):** `300,500 million spans × $0.16/million = ~$48,080/month`
*   **Traces subtotal:** **~$48,080/month**, for a total of **~$68,400/month**

The Consumption card bills traces per ingested GB instead: `315,837 GB × $0.30/GB = ~$94,750/month` before logs and metrics.

## What's included and what's billed separately

*   **Included:** unlimited users, 7 days of hot log retention, 18 months of metric retention with 6 data points per minute per series, 10 days of trace retention, and a 14-day free trial.
*   **Plan choice:** Subscription, billed annually or monthly at 1.2× the annual price, or Consumption, metered per unit through AWS Marketplace. Logs are $0.92 per GB ingested per day on both cards; metrics are $0.40 per 1,000 series per day on the Subscription card and $0.20 on the Consumption card; traces are $0.16 per million spans per day on the Subscription card and $0.30 per ingested GB per day on the Consumption card. At the consumption rates the totals are ~$14,300/month for logs and metrics and ~$109,000/month with traces.
*   **Billed separately:** retention beyond 7 days at the per-GB per-day rates above, overages on demand at 1.4× the subscription rate, and volume discounts and multi-region hosting by negotiation. Prices are AWS us-east; other regions and cloud providers vary in cost.
*   **Traces:** priced per span on the Subscription card and per GB on the Consumption card; priced in the with-traces figure above, not in the logs-and-metrics estimate.

## Cost comparison

| Category | Micromegas | Logz.io |
| :--- | :--- | :--- |
| **Logs + metrics** | ~$1,100/month (includes all traces) | ~$20,300/month (90-day logs: 7 days hot + 83 days cold) |
| **With traces** | ~$1,100/month | ~$68,400/month (10-day trace retention) |
| **Ratio** | **1×** | **~18× / ~62×** |

With 90-day warm logs the logs-and-metrics figure is ~$29,900/month (~27×), with 90-day hot logs ~$40,200/month (~37×), and with the included 7-day retention ~$19,600/month (~18×).

## Feature comparison

Logz.io is an OpenSearch-based platform with capabilities Micromegas lacks. The gaps are listed here next to the cost figures.

### Logz.io has, Micromegas doesn't

| Logz.io feature | What it does | Micromegas today |
| :--- | :--- | :--- |
| Cloud SIEM | Detection rules and investigations over the same ingested logs | Absent; SQL can scan logs for known patterns, but there is no SIEM rule set or investigation workflow |
| AI agent and RCA (OrionIQ) | In-app assistant that answers questions and investigates root cause, billed at $10 per 1M tokens or per AI agent workflow/invocation | [MCP server](../admin/mcp.md) so outside agents can query; no in-app assistant, auto-investigation or scheduled agents |
| Alerting | Alert rules and conditions, Alert Manager, log alerts and notification endpoints | No alert engine; alerting goes through the [Grafana plugin](../grafana/index.md) |
| Drop Filters and Data Optimization Hub | Drop or filter records before indexing to cut volume and cost | No ingest-time drop filter; data lands in object storage and is materialized on demand |
| LogMetrics | Converts log records into metric series as they are ingested | No log-to-metric conversion; metrics come from instrumented code or OTLP |
| Warm and cold tiers with Archive & Restore | Cheaper storage tiers for older logs and a restore path back to hot | Object storage with per-tag retention; no tier pricing or restore workflow |
| Kubernetes 360, App 360 and the service map | Curated views for clusters, applications and service dependencies | No Kubernetes views, APM service map or prebuilt application views |
| 300+ integrations and managed Telemetry Collector | Connectors for common sources and a hosted collector fleet | OTLP/HTTP ingestion, native SDKs, and CloudWatch, Firehose, EventBridge and Redis integrations |
| OpenSearch Dashboards features | Live tail, saved searches, log patterns and exceptions | The web app and notebooks over SQL, with [screens as code](../web-app/notebooks/screens-as-code.md) for dashboards; no live tail, saved searches UI, log patterns or exceptions |
| PromQL querying and metric visualizations | PromQL queries and Prometheus-style metric views | SQL only; no PromQL |
| SAML SSO, RBAC and compliance certifications | Enterprise identity, roles and audited compliance | OIDC plus audience-based access control and groups ([authorization](../admin/authorization.md)); no SAML, roles or certifications |

### Micromegas has a partial version

*   **Alerting:** the [Grafana plugin](../grafana/index.md) covers dashboard alerting; there is no native alert engine.
*   **Access control:** OIDC providers with audience-based access control and groups, but no SAML and no roles.
*   **Tracing UI:** per-process trace views and flame graphs, but no APM service map or trace comparison.
*   **Log retention:** object storage with per-tag retention horizons, but no tier pricing or restore workflow.
*   **Dashboards:** the analytics web app and the Grafana plugin, but no OpenSearch-style log search UI.

### Comes from being a vendor

*   24/7 support and a customer success engineer.
*   Compliance certifications and a trust center.
*   Nothing to operate.
*   A 14-day free trial and ready-made dashboards.

### Where Micromegas is ahead

*   Full SQL over logs, metrics and traces with joins, instead of OpenSearch queries and PromQL.
*   Very high volume with no sampling.
*   High-frequency CPU tracing for games and native code, including the Unreal plugin.
*   Notebooks with Perfetto export, 3D map cells, and DataFusion running in the browser.
*   Retention bounded only by object-storage cost.
*   Apache-2.0 license, no paid tier, data in your own cloud account.

The gaps differ in how hard they are to close. Cloud SIEM and an investigation agent are large separate investments. Alerting, drop filters, LogMetrics and a service map could be built on what exists. SAML and roles are additive to the existing OIDC and audience-based access control. Tiered storage is out of scope by philosophy, since raw data is already kept in the cheapest tier and materialized on demand. See [When to Use Micromegas](../when-to-use/index.md) for the general limits.

## Qualitative differences

*   **Cost Driver:** Logz.io bills three meters on three rate cards, and retention past 7 days is priced per GB per day: 90 days of hot retention costs ~3.7× the 7-day rate. Micromegas's cost is one infrastructure bill, dominated by object storage.

*   **Platform Philosophy:**
    *   **Logz.io** is an OpenSearch-based SaaS with curated dashboards, cost-optimization tooling and AI agents.
    *   **Micromegas** is a SQL lakehouse: one storage and query layer for all telemetry types, queried with general-purpose SQL.

*   **User Access:** both sides offer unlimited seats, so seats are no differentiator.

*   **Control & Data Ownership:** Logz.io is SaaS on AWS with other regions priced on request; Micromegas is self-hosted Apache-2.0 in your own cloud account.

## Sources

[Logz.io Pricing](https://logz.io/pricing/), [Logz.io consumption-based pricing on AWS FAQ](https://logz.io/consumption-based-pricing-aws-faq/), [Logz.io multi-tiered storage](https://logz.io/platform/features/multi-tiered-storage/), [Logz.io Cloud SIEM](https://logz.io/platform/cloud-siem/). Back to [all SaaS vendor comparisons](../when-to-use/saas-vendors.md#at-a-glance).

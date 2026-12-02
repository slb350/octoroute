use super::*;

fn usage_event(
    ts: i64,
    route: &str,
    lease_id: Option<&str>,
    model: &str,
    status_code: u16,
    input_tokens: u64,
) -> NewUsageEvent {
    NewUsageEvent {
        ts,
        client_name: "oxygen-worker".to_string(),
        route: route.to_string(),
        lease_id: lease_id.map(str::to_string),
        job_id: Some("job-usage".to_string()),
        target_kind: "provider".to_string(),
        target_name: "kimi".to_string(),
        member_name: None,
        model: model.to_string(),
        protocol: "anthropic".to_string(),
        status_code,
        input_tokens,
        output_tokens: 10,
        cache_read_tokens: 5,
        cache_write_tokens: 2,
        duration_ms: 100,
    }
}

#[test]
fn query_usage_filters_by_route_and_inclusive_until_bounds() {
    let store = StateStore::in_memory().expect("memory store");
    let base = 1_800_000_000;

    store.enqueue_usage(usage_event(base - 1, "worker", None, "m1", 200, 10));
    store.enqueue_usage(usage_event(base, "worker", None, "m1", 200, 20));
    store.enqueue_usage(usage_event(base + 50, "supervisor", None, "m1", 200, 30));
    store.enqueue_usage(usage_event(base + 100, "worker", None, "m1", 200, 40));
    store.enqueue_usage(usage_event(base + 101, "worker", None, "m1", 200, 50));

    let bounded = store
        .query_usage(&UsageFilter {
            route: Some("worker".to_string()),
            since: Some(base),
            until: Some(base + 100),
            ..UsageFilter::default()
        })
        .expect("usage query");

    // Must include ts == base and ts == base + 100 for route == "worker",
    // excluding ts == base - 1, ts == base + 101, and route == "supervisor".
    assert_eq!(bounded.totals.requests, 2);
    assert_eq!(bounded.totals.input_tokens, 60);
    assert_eq!(bounded.breakdown.len(), 1);
}

#[test]
fn usage_aggregates_and_lease_usage_count_error_requests_at_status_400_boundary() {
    let store = StateStore::in_memory().expect("memory store");
    let base = 1_800_000_000;

    // 399 is NOT an error request; 400 and 502 ARE error requests.
    store.enqueue_usage(usage_event(base, "worker", Some("ls-err"), "m1", 399, 10));
    store.enqueue_usage(usage_event(
        base + 1,
        "worker",
        Some("ls-err"),
        "m1",
        400,
        20,
    ));
    store.enqueue_usage(usage_event(
        base + 2,
        "worker",
        Some("ls-err"),
        "m2",
        502,
        30,
    ));
    store.enqueue_usage(usage_event(
        base + 3,
        "worker",
        Some("ls-ok"),
        "m2",
        200,
        40,
    ));

    let lease_err = store.lease_usage("ls-err").expect("lease err usage");
    assert_eq!(lease_err.requests, 3);
    assert_eq!(lease_err.error_requests, 2);
    assert_eq!(lease_err.input_tokens, 60);

    let lease_ok = store.lease_usage("ls-ok").expect("lease ok usage");
    assert_eq!(lease_ok.requests, 1);
    assert_eq!(lease_ok.error_requests, 0);

    let lease_empty = store.lease_usage("ls-missing").expect("lease empty usage");
    assert_eq!(lease_empty.requests, 0);
    assert_eq!(lease_empty.error_requests, 0);

    let summary = store
        .query_usage(&UsageFilter {
            job_id: Some("job-usage".to_string()),
            ..UsageFilter::default()
        })
        .expect("summary");
    assert_eq!(summary.totals.requests, 4);
    assert_eq!(summary.totals.error_requests, 2);
    assert_eq!(summary.breakdown.len(), 2);
    assert_eq!(summary.breakdown[0].model, "m1");
    assert_eq!(summary.breakdown[0].totals.requests, 2);
    assert_eq!(summary.breakdown[0].totals.error_requests, 1);
    assert_eq!(summary.breakdown[1].model, "m2");
    assert_eq!(summary.breakdown[1].totals.requests, 2);
    assert_eq!(summary.breakdown[1].totals.error_requests, 1);
}

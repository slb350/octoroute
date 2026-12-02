use super::*;
use crate::gateway::fabric::test_support::example_config;

#[test]
fn from_previous_preserves_matching_counters_and_drops_removed_targets() {
    let base_config = example_config();
    let prev = FabricMetrics::from_previous(&base_config, None);

    // Populate every counter family on the previous metrics snapshot.
    let kept_pool = base_config
        .local_pools
        .keys()
        .next()
        .expect("example config has pools")
        .clone();
    let kept_provider = base_config
        .providers
        .keys()
        .next()
        .expect("example config has providers")
        .clone();

    prev.record_pool_admitted(&kept_pool);
    prev.record_pool_rejected(&kept_pool, PoolAdmissionState::Busy);
    prev.record_pool_fallback(&kept_pool, FallbackTrigger::Busy);
    prev.record_admitted(&kept_provider);
    prev.record_rejected(&kept_provider, ProviderAdmissionState::RateLimited);
    prev.record_response(&kept_provider, ProviderResponseOutcome::RateLimited);
    prev.record_fallback(&kept_provider, FallbackTrigger::RateLimited);
    prev.record_probe(&kept_provider, ProviderAdmissionState::Ready);
    prev.record_tokens(&format!("pool:{kept_pool}"), 11, 22, 33, 44);
    prev.record_tokens(&format!("provider:{kept_provider}"), 55, 66, 77, 88);
    prev.record_routing_latency(Duration::from_millis(25));

    // Build a reloaded config that keeps only kept_pool & kept_provider, removes any others,
    // and adds a brand-new pool & brand-new provider.
    let mut reloaded_config = base_config.clone();
    let pool_template = reloaded_config
        .local_pools
        .get(&kept_pool)
        .expect("kept pool")
        .clone();
    reloaded_config.local_pools.clear();
    reloaded_config
        .local_pools
        .insert(kept_pool.clone(), pool_template.clone());
    reloaded_config
        .local_pools
        .insert("added_pool".to_string(), pool_template);

    let provider_template = reloaded_config
        .providers
        .get(&kept_provider)
        .expect("kept provider")
        .clone();
    reloaded_config.providers.clear();
    reloaded_config
        .providers
        .insert(kept_provider.clone(), provider_template.clone());
    reloaded_config
        .providers
        .insert("added_provider".to_string(), provider_template);

    let reloaded = FabricMetrics::from_previous(&reloaded_config, Some(&prev));

    // Kept pool counters preserved.
    let pool_c = reloaded.pools.get(&kept_pool).expect("kept pool counters");
    assert_eq!(pool_c.admissions[0].load(Ordering::Relaxed), 1); // admitted
    assert_eq!(pool_c.admissions[4].load(Ordering::Relaxed), 1); // busy
    assert_eq!(pool_c.fallbacks[0].load(Ordering::Relaxed), 1); // busy

    // Kept provider counters preserved.
    let prov_c = reloaded
        .providers
        .get(&kept_provider)
        .expect("kept provider counters");
    assert_eq!(prov_c.admissions[0].load(Ordering::Relaxed), 1); // admitted
    assert_eq!(prov_c.admissions[7].load(Ordering::Relaxed), 1); // rate_limited
    assert_eq!(prov_c.responses[1].load(Ordering::Relaxed), 1); // rate_limited
    assert_eq!(prov_c.fallbacks[4].load(Ordering::Relaxed), 1); // rate_limited
    assert_eq!(prov_c.probes[0].load(Ordering::Relaxed), 1); // ready

    // Token counters preserved for kept pool and provider.
    let pool_tok = reloaded
        .tokens
        .get(&format!("pool:{kept_pool}"))
        .expect("kept pool tokens");
    assert_eq!(pool_tok.kinds[0].load(Ordering::Relaxed), 11);
    assert_eq!(pool_tok.kinds[1].load(Ordering::Relaxed), 22);
    assert_eq!(pool_tok.kinds[2].load(Ordering::Relaxed), 33);
    assert_eq!(pool_tok.kinds[3].load(Ordering::Relaxed), 44);

    let prov_tok = reloaded
        .tokens
        .get(&format!("provider:{kept_provider}"))
        .expect("kept provider tokens");
    assert_eq!(prov_tok.kinds[0].load(Ordering::Relaxed), 55);
    assert_eq!(prov_tok.kinds[1].load(Ordering::Relaxed), 66);
    assert_eq!(prov_tok.kinds[2].load(Ordering::Relaxed), 77);
    assert_eq!(prov_tok.kinds[3].load(Ordering::Relaxed), 88);

    // Routing histogram preserved.
    assert_eq!(reloaded.routing_count.load(Ordering::Relaxed), 1);
    assert_eq!(
        reloaded.routing_sum_nanos.load(Ordering::Relaxed),
        25_000_000
    );
    assert_eq!(reloaded.routing_buckets[2].load(Ordering::Relaxed), 0); // le=0.01
    assert_eq!(reloaded.routing_buckets[3].load(Ordering::Relaxed), 1); // le=0.025

    // Removed targets dropped; newly added targets start at 0.
    for old_pool in base_config.local_pools.keys() {
        if old_pool != &kept_pool {
            assert!(!reloaded.pools.contains_key(old_pool));
            assert!(!reloaded.tokens.contains_key(&format!("pool:{old_pool}")));
        }
    }
    for old_prov in base_config.providers.keys() {
        if old_prov != &kept_provider {
            assert!(!reloaded.providers.contains_key(old_prov));
            assert!(
                !reloaded
                    .tokens
                    .contains_key(&format!("provider:{old_prov}"))
            );
        }
    }
    let added_pool_c = reloaded.pools.get("added_pool").expect("added pool");
    assert_eq!(added_pool_c.admissions[0].load(Ordering::Relaxed), 0);
    let added_prov_c = reloaded
        .providers
        .get("added_provider")
        .expect("added provider");
    assert_eq!(added_prov_c.admissions[0].load(Ordering::Relaxed), 0);
    let added_tok = reloaded
        .tokens
        .get("pool:added_pool")
        .expect("added pool tokens");
    assert_eq!(added_tok.kinds[0].load(Ordering::Relaxed), 0);

    // Mutating reloaded does not mutate prev.
    reloaded.record_pool_admitted(&kept_pool);
    assert_eq!(
        prev.pools.get(&kept_pool).expect("prev pool").admissions[0].load(Ordering::Relaxed),
        1
    );
    assert_eq!(pool_c.admissions[0].load(Ordering::Relaxed), 2);
}

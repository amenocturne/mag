#[path = "support/cache_scenarios.rs"]
mod cache_scenarios;

use cache_scenarios::*;

#[test]
fn every_scenario_gives_its_expected_result_and_a_profile() {
    for &scenario in SCENARIOS {
        let sample = run_sample(scenario);
        assert!(sample.compile_profile.total_duration_ns > 0, "{}", scenario);
        assert!(sample.target_duration_ns >= sample.compile_profile.total_duration_ns);
    }
}

#[test]
fn repeat_setup_is_outside_the_single_profiled_target_operation() {
    let (samples, raw_batch_ns) = run_batch("identical-repeat-module-chain", 2);
    assert_eq!(samples.len(), 2);
    for sample in &samples {
        assert!(sample.compile_profile.counters.modules_loaded <= 2);
    }
    assert!(
        raw_batch_ns
            >= samples
                .iter()
                .map(|sample| sample.target_duration_ns)
                .sum::<u64>(),
        "batch timing contains the target operations but excludes preparation"
    );
}

#[test]
fn identical_failure_is_recomputed_without_caching() {
    let sample = run_sample("identical-repeat-broken-module");
    assert!(sample.compile_profile.phases.module_read_ns > 0);
}

#[test]
fn project_storage_preserves_every_catalog_scenario() {
    for &scenario in SCENARIOS {
        run_project_sample(scenario);
    }
}

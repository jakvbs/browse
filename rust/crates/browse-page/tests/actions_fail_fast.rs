//! Action fail-fast checks against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_timeouts_allow_slow_controls_to_become_ready() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/slow",
        r###"<!doctype html><title>Loading</title>
<button id="submit" disabled onclick="document.title='clicked'">Save</button>
<input id="model" readonly>"###,
    );
    h.ok("navigate", json!({ "url": url })).await;

    h.ok("eval", json!({ "expression": "setTimeout(() => document.querySelector('#submit').disabled = false, 3200)" })).await;
    h.ok("click", json!({ "selector": "#submit", "timeout": 6500 })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, r#""clicked""#);

    // Explicitly requesting the default duration must also bypass the early cutoff.
    h.ok("eval", json!({ "expression": "setTimeout(() => document.querySelector('#model').readOnly = false, 3200)" })).await;
    h.ok("fill", json!({ "selector": "#model", "value": "Pegasus", "timeout": 10000 })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.querySelector('#model').value" })).await, r#""Pegasus""#);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hidden_and_disabled_targets_fail_fast() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/stuck",
        r###"<!doctype html><title>Stuck</title>
<a id="retire" href="#retire" style="display:none">Retire</a>
<button id="disabled-btn" disabled onclick="window.hit = true">Save</button>
<label>Model <input id="model" disabled></label>"###,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let started = std::time::Instant::now();
    let hidden = h.err("click", json!({ "selector": "#retire" })).await;
    assert!(hidden.contains("is not visible"), "{hidden}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(2_000) && started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());

    let started = std::time::Instant::now();
    let disabled = h.err("click", json!({ "selector": "#disabled-btn" })).await;
    assert!(disabled.contains("is disabled"), "{disabled}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(2_000) && started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());

    let started = std::time::Instant::now();
    let fill_disabled = h.err("fill", json!({ "selector": "#model", "value": "Pegasus" })).await;
    assert!(fill_disabled.contains("is disabled"), "{fill_disabled}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(2_000) && started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());

    // Shorter caller timeout (< 2400 ms) is still honored.
    let started = std::time::Instant::now();
    let short = h.err("click", json!({ "selector": "#retire", "timeout": 400 })).await;
    assert!(short.contains("is not visible"), "{short}");
    assert!(started.elapsed() < std::time::Duration::from_millis(1_500), "took {:?}", started.elapsed());

    // force: true still bypasses disabled checks.
    h.ok("click", json!({ "selector": "#disabled-btn", "force": true })).await;
}

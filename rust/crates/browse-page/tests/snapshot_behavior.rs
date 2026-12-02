//! Snapshot clickable refs, stable ref ids, modal scoping, and settle behavior against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_timeout_waits_for_a_clickable_to_gain_its_role() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/late-link", r###"<!doctype html><a id="add" onclick="document.title='added'">Add</a>"###);
    h.ok("navigate", json!({ "url": url })).await;
    let snap = h.ok("snapshot", json!({})).await;
    ref_of(&snap, "clickable \"Add\"");

    h.ok("eval", json!({ "expression": "setTimeout(() => document.querySelector('#add').href = '#add', 3200)" })).await;
    h.ok("click", json!({ "selector": "internal:role=link[name=\"Add\"i]", "timeout": 6500 })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, r#""added""#);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clickable_refs_close_icon_naming_modal_scoping_and_role_hints() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/gear",
        r###"<!doctype html><title>Gear</title>
<header><nav aria-label="Main"><a href="#dashboard">Dashboard</a> <a href="#gear">Gear</a></nav></header>
<main><h1>My Gear</h1>
  <table id="shoes"><thead><tr><th>Name</th><th>Distance</th></tr></thead><tbody>
    <tr><td><a class="edit" data-id="1">Saucony Guide 19</a></td><td>412 km</td></tr>
    <tr><td><a class="edit" data-id="2">Hoka Clifton 9</a></td><td>288 km</td></tr>
  </tbody></table>
  <a id="add-shoes">Add Shoes</a>
  <span id="kudos" onclick="window.clicked.push('kudos')">Give kudos</span>
  <ul id="runs">
    <li>Run A <button onclick="window.clicked.push('del-A')">Delete</button></li>
    <li>Run B <button onclick="window.clicked.push('del-B')">Delete</button></li>
  </ul>
</main>
<div class="ui-widget-overlay ui-front" hidden style="position:fixed;inset:0;background:#aaa;opacity:.3;z-index:100"></div>
<div class="ui-dialog ui-widget ui-front" role="dialog" aria-labelledby="ui-id-1" hidden style="position:fixed;top:40px;left:200px;width:320px;z-index:101;background:#fff">
  <div class="ui-dialog-titlebar">
    <span id="ui-id-1" class="ui-dialog-title">Edit Shoes</span>
    <button type="button" class="ui-button ui-dialog-titlebar-close" onclick="window.clicked.push('close')"><span class="ui-icon ui-icon-closethick"></span></button>
  </div>
  <div class="ui-dialog-content"><label>Nickname <input name="nickname" value="Guide"></label></div>
  <div class="ui-dialog-buttonpane"><button type="button" onclick="window.clicked.push('save')">Save</button></div>
</div>
<script>
window.clicked = []
document.addEventListener("click", (event) => {
  const edit = event.target.closest("a.edit")
  if (edit) window.clicked.push("edit " + edit.dataset.id)
  if (event.target.closest("#add-shoes")) window.clicked.push("add")
})
window.openEdit = () => document.querySelectorAll(".ui-widget-overlay, .ui-dialog").forEach((el) => el.hidden = false)
window.closeEdit = () => document.querySelectorAll(".ui-widget-overlay, .ui-dialog").forEach((el) => el.hidden = true)
</script>"###,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let snap = h.ok("snapshot", json!({})).await;
    let guide = ref_of(&snap, "clickable \"Saucony Guide 19\"");
    let hoka = ref_of(&snap, "clickable \"Hoka Clifton 9\"");
    let add = ref_of(&snap, "clickable \"Add Shoes\"");
    let kudos = ref_of(&snap, "clickable \"Give kudos\"");
    assert!(!snap.contains("link \"Saucony Guide 19\""), "{snap}");

    h.ok("click", json!({ "ref": guide })).await;
    h.ok("click", json!({ "ref": add })).await;
    h.ok("click", json!({ "ref": kudos })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "window.clicked", "world": "main" })).await, r#"["edit 1","add","kudos"]"#);

    // Missing getByRole on a clickable fails fast (~2.4s, not 10s) and points to its ref.
    let started = std::time::Instant::now();
    let miss = h.err("click", json!({ "selector": "internal:role=link[name=\"Add Shoes\"i]" })).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    assert!(miss.contains(&format!("no link named \"Add Shoes\"; the snapshot has clickable \"Add Shoes\" [ref={add}]: use ref(\"{add}\")")), "{miss}");

    // Open jQuery UI modal dialog: snapshot auto-scopes to it, names the icon-only close button "Close".
    h.ok("eval", json!({ "expression": "window.openEdit()", "world": "main" })).await;
    let scoped = h.ok("snapshot", json!({})).await;
    assert!(scoped.starts_with("scoped to the open dialog \"Edit Shoes\" (jQuery UI dialog); the page behind it is not shown (scope: \"page\" to include it)\n"), "{scoped}");
    assert!(!scoped.contains("Saucony Guide 19"), "{scoped}");
    let close = ref_of(&scoped, "button \"Close\"");
    h.ok("click", json!({ "ref": close })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "window.clicked.at(-1)", "world": "main" })).await, "\"close\"");

    // scope: "page" includes the page behind the dialog and preserves the original ref ids.
    let whole = h.ok("snapshot", json!({ "scope": "page" })).await;
    assert!(!whole.starts_with("scoped to"), "{whole}");
    assert_eq!(ref_of(&whole, "clickable \"Saucony Guide 19\""), guide);
    assert_eq!(ref_of(&whole, "clickable \"Hoka Clifton 9\""), hoka);
    assert_eq!(ref_of(&whole, "button \"Close\""), close);

    // Renaming a clickable ref makes it fail stale cleanly.
    h.ok("eval", json!({ "expression": "window.closeEdit(); document.getElementById('kudos').textContent = 'Kudos given'", "world": "main" })).await;
    let stale = h.err("click", json!({ "ref": kudos })).await;
    assert!(stale.contains(&format!("ref {kudos} is stale: span \"Give kudos\" now reads \"Kudos given\"")), "{stale}");
}

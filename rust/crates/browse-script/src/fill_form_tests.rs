use super::*;

#[derive(Clone)]
struct FakeControl {
    kind: &'static str,
    value: String,
    checked: bool,
    disabled: bool,
    max_len: Option<usize>,
    options: Vec<(String, String)>,
}

struct FakeFormState {
    snapshot: String,
    controls: std::collections::HashMap<String, FakeControl>,
    clicks: Vec<String>,
    fills: Vec<String>,
    keys: Vec<String>,
    enable_on_keyboard: Option<String>,
    typed_brand: Option<String>,
}

struct FakeFormTool {
    name: &'static str,
    state: Arc<std::sync::Mutex<FakeFormState>>,
}

#[async_trait]
impl Tool for FakeFormTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }
    }
    async fn call(&self, _ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let mut s = self.state.lock().unwrap();
        Ok(match self.name {
            "snapshot" => ToolOutput::text(s.snapshot.clone()),
            "click" => {
                if let Some(r) = args["ref"].as_str() {
                    s.clicks.push(r.to_string());
                }
                ToolOutput::text(json!({ "clicked": args["ref"] }).to_string())
            }
            "fill" => {
                let r = args["ref"].as_str().unwrap_or_default().to_string();
                s.fills.push(r.clone());
                if let Some(ctrl) = s.controls.get_mut(&r) {
                    if let Some(checked) = args["checked"].as_bool() {
                        ctrl.checked = checked;
                    } else if let Some(value) = args["value"].as_str() {
                        ctrl.value = match ctrl.max_len {
                            Some(max) => value.chars().take(max).collect(),
                            None => value.to_string(),
                        };
                    }
                }
                ToolOutput::text(json!({ "filled": [{ "target": r }] }).to_string())
            }
            "select" => {
                let r = args["ref"].as_str().unwrap_or_default().to_string();
                let val = args["values"][0].as_str().unwrap_or_default().to_string();
                if let Some(ctrl) = s.controls.get_mut(&r) {
                    ctrl.value = val.clone();
                }
                ToolOutput::text(json!({ "selected": [val] }).to_string())
            }
            "type" => {
                let text = args["text"].as_str().unwrap_or_default().to_string();
                s.keys.push(format!("type:{text}"));
                s.typed_brand = Some(text);
                ToolOutput::text(json!({ "typed": 1 }).to_string())
            }
            "press" => {
                let key = args["key"].as_str().unwrap_or_default().to_string();
                s.keys.push(format!("press:{key}"));
                if key == "Tab"
                    && let Some(target_ref) = s.enable_on_keyboard.clone()
                {
                    if let Some(typed) = s.typed_brand.clone()
                        && let Some(select) = s.controls.get_mut("e1")
                        && let Some((val, _)) = select.options.iter().find(|(_, label)| label.eq_ignore_ascii_case(&typed))
                    {
                        select.value = val.clone();
                    }
                    if let Some(ctrl) = s.controls.get_mut(&target_ref) {
                        ctrl.disabled = false;
                    }
                }
                ToolOutput::text(json!({ "pressed": [key] }).to_string())
            }
            "eval" => {
                let r = args["ref"].as_str().unwrap_or_default();
                let expr = args["expression"].as_str().unwrap_or_default();
                let Some(ctrl) = s.controls.get_mut(r) else {
                    return Ok(ToolOutput::error(format!("unknown ref {r}")));
                };
                let value = if expr.contains("HTMLSelectElement") && expr.contains("password") {
                    json!(ctrl.kind)
                } else if expr.contains("getBoundingClientRect") {
                    json!({ "visible": true, "enabled": !ctrl.disabled })
                } else if expr.contains("select.options") {
                    let wanted = args["arg"]["v"].as_str().unwrap_or_default();
                    let found = ctrl
                        .options
                        .iter()
                        .find(|(v, l)| l == wanted || v == wanted)
                        .or_else(|| ctrl.options.iter().find(|(v, l)| l.eq_ignore_ascii_case(wanted) || v.eq_ignore_ascii_case(wanted)));
                    match found {
                        Some((v, l)) => json!({ "label": l, "value": v }),
                        None => json!(format!("no option \"{wanted}\" among {} options", ctrl.options.len())),
                    }
                } else if expr.contains("selectedIndex = -1") {
                    ctrl.value.clear();
                    Value::Null
                } else if expr.contains("aria-checked") {
                    json!(ctrl.checked)
                } else if expr.contains("selectedOptions") {
                    let label = ctrl.options.iter().find(|(v, _)| v == &ctrl.value).map(|(_, l)| l.clone()).unwrap_or_default();
                    json!(label)
                } else if expr.contains("isContentEditable") {
                    json!(ctrl.value)
                } else {
                    json!(ctrl.value)
                };
                ToolOutput::text(value.to_string())
            }
            _ => ToolOutput::text(""),
        })
    }
}

fn form_state() -> Arc<std::sync::Mutex<FakeFormState>> {
    let mut controls = std::collections::HashMap::new();
    controls.insert("e1".into(), FakeControl { kind: "select", value: "".into(), checked: false, disabled: false, max_len: None, options: vec![("".into(), "Select".into()), ("saucony".into(), "Saucony".into()), ("hoka".into(), "Hoka".into())] });
    controls.insert("e2".into(), FakeControl { kind: "text", value: "".into(), checked: false, disabled: false, max_len: Some(12), options: vec![] });
    controls.insert("e3".into(), FakeControl { kind: "text", value: "".into(), checked: false, disabled: false, max_len: None, options: vec![] });
    controls.insert("e4".into(), FakeControl { kind: "checkbox", value: "".into(), checked: false, disabled: false, max_len: None, options: vec![] });
    controls.insert("e5".into(), FakeControl { kind: "radio", value: "".into(), checked: false, disabled: false, max_len: None, options: vec![] });
    controls.insert("e6".into(), FakeControl { kind: "password", value: "".into(), checked: false, disabled: false, max_len: None, options: vec![] });
    Arc::new(std::sync::Mutex::new(FakeFormState {
        snapshot: [
            "scoped to the open dialog \"Add Shoes\" (modal dialog); the page behind it is not shown (scope: \"page\" to include it)",
            "  - combobox \"Brand\" [ref=e1 selected=\"Select\" 3 options]",
            "  - textbox \"Nickname\" [ref=e2]",
            "  - textbox \"Description\" [ref=e3]",
            "  - checkbox \"Run\" [ref=e4 unchecked]",
            "  - radio \"Express\" [ref=e5 unchecked]",
            "  - textbox \"Secret\" [ref=e6]",
            "  - button \"Add Shoes\" [ref=e7]",
        ]
        .join("\n"),
        controls,
        clicks: vec![],
        fills: vec![],
        keys: vec![],
        enable_on_keyboard: None,
        typed_brand: None,
    }))
}

fn form_execute(state: Arc<std::sync::Mutex<FakeFormState>>) -> Arc<dyn Tool> {
    let fakes: Vec<Arc<dyn Tool>> = ["snapshot", "eval", "fill", "select", "click", "type", "press"]
        .into_iter()
        .map(|name| Arc::new(FakeFormTool { name, state: state.clone() }) as Arc<dyn Tool>)
        .collect();
    crate::tools(&fakes).remove(0)
}

async fn run_form(state: Arc<std::sync::Mutex<FakeFormState>>, code: &str) -> (String, ToolOutput) {
    let output = form_execute(state).call(context(), json!({ "code": code, "tab": 7 })).await.unwrap();
    let text = output.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.clone()) } else { None }).collect::<Vec<_>>().join("\n");
    (text, output)
}

#[tokio::test]
async fn fill_form_reads_back_verifies_and_never_auto_submits() {
    let state = form_state();
    let (text, output) = run_form(
        state.clone(),
        r#"return await fillForm({ Brand: "Saucony", Nickname: "Race day", Description: "Daily trainer", Run: true, Express: true, Secret: "s3cr3t" })"#,
    )
    .await;
    assert!(!output.is_error, "{text}");
    let body: Value = serde_json::from_str(text.split_once("\n\n").unwrap().1).unwrap();
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["submitted"], false, "{body}");
    assert!(body.get("submit").is_none(), "{body}");
    assert_eq!(body["fields"][0]["actual"], "Saucony");
    assert_eq!(body["fields"][0]["path"], "select");
    assert_eq!(body["fields"][1]["actual"], "Race day");
    assert_eq!(body["fields"][2]["actual"], "Daily trainer");
    assert_eq!(body["fields"][3]["actual"], true);
    assert_eq!(body["fields"][4]["actual"], true);
    assert_eq!(body["fields"][4]["path"], "check");
    assert_eq!(body["fields"][5]["expected"], "[hidden]");
    assert_eq!(body["fields"][5]["actual"], "[hidden]");
    assert!(state.lock().unwrap().clicks.is_empty(), "must never auto-submit");

    // Readback mismatch (Nickname maxlength 12) blocks submit even when submit is explicitly requested.
    let state = form_state();
    let (text, output) = run_form(
        state.clone(),
        r#"return await fillForm({ Brand: "Saucony", Nickname: "My very long nickname" }, { submit: "Add Shoes" })"#,
    )
    .await;
    assert!(!output.is_error, "{text}");
    let body: Value = serde_json::from_str(text.split_once("\n\n").unwrap().1).unwrap();
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(body["submitted"], false, "{body}");
    assert_eq!(body["submit"]["clicked"], false, "{body}");
    assert_eq!(body["fields"][1]["actual"], "My very long");
    assert_eq!(body["fields"][1]["ok"], false);
    assert!(state.lock().unwrap().clicks.is_empty(), "must not submit when readback differs");

    // Explicit submit clicks the named button when every field reads back as asked.
    let state = form_state();
    let (text, output) = run_form(
        state.clone(),
        r#"return await fillForm({ Brand: "Hoka", Nickname: "Tempo", Run: true }, { submit: "Add Shoes" })"#,
    )
    .await;
    assert!(!output.is_error, "{text}");
    let body: Value = serde_json::from_str(text.split_once("\n\n").unwrap().1).unwrap();
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["submitted"], true, "{body}");
    assert_eq!(body["submit"]["clicked"], true, "{body}");
    assert_eq!(state.lock().unwrap().clicks, vec!["e7"]);

    // Unresolved label fills nothing and names the open modal dialog scope.
    let state = form_state();
    let (text, output) = run_form(state.clone(), r#"return await fillForm({ Nickname: "Tempo", Colour: "Red" })"#).await;
    assert!(output.is_error, "{text}");
    assert!(text.contains("fillForm filled nothing: no control labelled \"Colour\""), "{text}");
    assert!(text.contains("scoped to the open dialog \"Add Shoes\"; pass scope: \"page\" to look behind it"), "{text}");
    assert!(state.lock().unwrap().fills.is_empty(), "typo must fill nothing");

    // Keyboard fallback re-chooses prior select when a dependent field stays disabled.
    let state = form_state();
    {
        let mut s = state.lock().unwrap();
        s.controls.get_mut("e2").unwrap().disabled = true;
        s.enable_on_keyboard = Some("e2".into());
    }
    let (text, output) = run_form(
        state.clone(),
        r#"return await fillForm({ Brand: "Saucony", Nickname: "Tempo" }, { enableTimeoutMs: 60 })"#,
    )
    .await;
    assert!(!output.is_error, "{text}");
    let body: Value = serde_json::from_str(text.split_once("\n\n").unwrap().1).unwrap();
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["fields"][0]["path"], "keyboard", "{body}");
    assert_eq!(body["fields"][1]["actual"], "Tempo", "{body}");
    assert_eq!(body["notes"].as_array().unwrap().len(), 1, "{body}");
    assert!(state.lock().unwrap().keys.contains(&"press:Tab".to_string()));
    assert!(!state.lock().unwrap().keys.contains(&"press:Escape".to_string()));
}

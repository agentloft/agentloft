//! `browser_batch`: several steps in one call (ADR-0017 §11), so that what
//! an agent already knows it will do next costs no turn of its own.
//!
//! Every step is checked before any runs: what can't work whatever the page
//! does (a missing target, a key that doesn't exist, a ref that is gone, a
//! step the tab doesn't allow) runs nothing. Then they run in order, each
//! once the page has dealt with the one before, and the first that fails,
//! or whose press something else took, ends it. The result says what each
//! did, which weren't run, and once at the end what changed on the page.

use super::automation::{Agent, DriveOptions};
use super::{changes, check_url, frames, input, origins, uploads};
use loft_page_script::{
    BrowserCommand, BrowserError, Helper, MAX_BATCH, Target, normalize_address,
};
use serde_json::{Value, json};

/// The elements a step acts on.
fn targets(step: &BrowserCommand) -> Vec<&Target> {
    match step {
        BrowserCommand::Click { target, .. }
        | BrowserCommand::Type { target, .. }
        | BrowserCommand::Paste { target, .. }
        | BrowserCommand::Press { target, .. }
        | BrowserCommand::Scroll { target, .. }
        | BrowserCommand::Fill { target, .. }
        | BrowserCommand::Select { target, .. }
        | BrowserCommand::Hover { target }
        | BrowserCommand::WaitFor { target, .. }
        | BrowserCommand::Upload { target, .. } => vec![target],
        BrowserCommand::Drag { from, to, .. } => vec![from, to],
        _ => Vec::new(),
    }
}

fn leaves(step: &BrowserCommand) -> bool {
    matches!(
        step,
        BrowserCommand::Navigate { .. }
            | BrowserCommand::Back
            | BrowserCommand::Forward
            | BrowserCommand::Reload
    )
}

/// What is wrong with a step whatever the page does.
fn check(step: &BrowserCommand, options: &DriveOptions) -> Result<(), String> {
    let element = |target: &Target| {
        if target.is_element() {
            Ok(())
        } else {
            Err("needs an element: ref or selector".to_owned())
        }
    };
    let place = |target: &Target| {
        if target.is_empty() {
            Err("needs a target: ref, selector, or x and y".to_owned())
        } else {
            Ok(())
        }
    };
    for target in targets(step) {
        if target.within.is_some() && !target.is_element() {
            return Err("within only narrows a selector: give one too".into());
        }
    }
    match step {
        BrowserCommand::Navigate { url } => {
            let url =
                normalize_address(url, &options.search_template).map_err(|e| e.to_string())?;
            if url.scheme() != "file" && check_url(url.as_str()).is_err() {
                return Err(format!("{url} can't be opened here"));
            }
            Ok(())
        }
        BrowserCommand::Click {
            target, modifiers, ..
        } => {
            place(target)?;
            modifiers
                .iter()
                .try_for_each(|m| input::check_modifier(m).map_err(|e| e.to_string()))
        }
        BrowserCommand::Hover { target } => place(target),
        BrowserCommand::Drag { from, to, .. } => place(from).and_then(|()| place(to)),
        BrowserCommand::Press { key, .. } => input::check_key(key).map_err(|e| e.to_string()),
        BrowserCommand::Fill {
            target,
            value,
            checked,
            ..
        } => {
            element(target)?;
            if value.is_none() && checked.is_none() {
                return Err("needs value (or checked)".into());
            }
            Ok(())
        }
        BrowserCommand::Select { target, values } => {
            element(target)?;
            if values.is_empty() {
                return Err("needs values".into());
            }
            Ok(())
        }
        BrowserCommand::Upload { target, files } => {
            element(target)?;
            if files.is_empty() {
                return Err("needs files".into());
            }
            let roots = uploads::upload_roots(&options.file_roots);
            files
                .iter()
                .try_for_each(|f| uploads::check_upload(f, &roots).map(drop))
        }
        BrowserCommand::Scroll {
            dx, dy, target, to, ..
        } => {
            if *dx == 0.0 && *dy == 0.0 && to.is_none() && !target.is_element() {
                return Err("needs dy, dx, to, or an element".into());
            }
            Ok(())
        }
        BrowserCommand::WaitFor {
            text,
            text_gone,
            target,
            url,
            state,
            ..
        } => {
            if text.is_none() && text_gone.is_none() && url.is_none() && !target.is_element() {
                return Err("needs text, text_gone, url, or an element".into());
            }
            match state.as_deref() {
                None | Some("visible" | "hidden" | "attached" | "detached") => Ok(()),
                Some(other) => Err(format!("{other:?} isn't a state")),
            }
        }
        BrowserCommand::Type { .. }
        | BrowserCommand::Paste { .. }
        | BrowserCommand::Dialog { .. }
        | BrowserCommand::Back
        | BrowserCommand::Forward
        | BrowserCommand::Reload
        | BrowserCommand::Eval { .. }
        | BrowserCommand::Snapshot { .. }
        | BrowserCommand::Screenshot(_) => Ok(()),
        other => Err(format!(
            "`{}` can't be a step: call it by itself",
            other.action()
        )),
    }
}

/// A step in a word or two, for the lists of a result.
fn label(step: &BrowserCommand) -> String {
    let on = targets(step)
        .first()
        .filter(|t| !t.is_empty())
        .map(|t| format!(" {}", t.label()))
        .unwrap_or_default();
    match step {
        BrowserCommand::Navigate { url } => format!("navigate {url}"),
        BrowserCommand::Press { key, .. } => format!("press {key}{on}"),
        _ => format!("{}{on}", step.action()),
    }
}

impl Agent<'_> {
    /// What is wrong with the steps, before any of them runs.
    async fn problems(&self, steps: &[BrowserCommand]) -> Vec<String> {
        let mut problems = Vec::new();
        let mut left_by = None;
        for (i, step) in steps.iter().enumerate() {
            let n = i + 1;
            let mut wrong =
                |why: String| problems.push(format!("step {n} ({}): {why}", label(step)));
            if let Err(why) = check(step, self.options) {
                wrong(why);
                continue;
            }
            for target in targets(step).into_iter().filter(|t| t.is_element()) {
                if let (Some(_), Some(k)) = (target.ref_id, left_by) {
                    wrong(format!(
                        "refs don't outlive the page, and step {k} leaves it: use a selector"
                    ));
                    continue;
                }
                if self.driver.dialogs.held().is_some() {
                    continue;
                }
                // Not there yet is fine for a selector, but not for a ref.
                let args = json!({ "target": super::interact::element_json(target) });
                let found = match frames::frame_of(target.ref_id) {
                    Some(frame) => self.frame_helper(frame, Helper::Describe, args).await,
                    None => self.helper(Helper::Describe, args).await,
                };
                match found {
                    Ok(found)
                        if matches!(
                            found["code"].as_str(),
                            Some("ref_not_found" | "bad_selector")
                        ) =>
                    {
                        wrong(found["error"].as_str().unwrap_or("bad target").to_owned());
                    }
                    Err(err @ BrowserError::Action(_)) if target.ref_id.is_some() => {
                        wrong(err.to_string());
                    }
                    _ => {}
                }
            }
            if leaves(step) {
                left_by = Some(n);
            }
        }
        problems
    }

    /// Run `steps` in order, up to the first that fails or is blocked.
    pub(super) async fn batch(&self, steps: Vec<BrowserCommand>) -> Result<Value, BrowserError> {
        if steps.is_empty() || steps.len() > MAX_BATCH {
            return Err(BrowserError::Action(format!(
                "a batch takes 1 to {MAX_BATCH} steps, not {}: nothing was run",
                steps.len()
            )));
        }
        let problems = self.problems(&steps).await;
        if !problems.is_empty() {
            return Err(BrowserError::Action(format!(
                "nothing was run, {} of the {} steps can't work:\n{}",
                problems.len(),
                steps.len(),
                problems.join("\n")
            )));
        }
        let before = self.look_before().await;
        let mut done = Vec::new();
        let mut look = None;
        let mut stopped = None;
        for (i, step) in steps.iter().enumerate() {
            if !self.options.wanted.still() {
                stopped = Some("the turn was stopped".to_owned());
                break;
            }
            if let Err(err) = self.browser.may_drive(self.page, step) {
                stopped = Some(err.to_string());
                break;
            }
            self.browser.tell_driven(self.page, self.driver);
            // As a person moves on a website, whatever page this began on.
            let mut options = self.options.clone();
            let url = super::lock(&self.page.state).info.url.clone();
            options.human_input |= options.human_on_sites && !origins::is_local(&url);
            let agent = Agent {
                browser: self.browser,
                page: self.page,
                driver: self.driver,
                options: &options,
            };
            let step_before = agent.step_before();
            let next = steps.get(i + 1);
            match agent.run_one(step.clone()).await {
                Err(err) => {
                    stopped = Some(err.to_string());
                    break;
                }
                Ok(mut result) => {
                    if next.is_some() && changes::look_after(step).is_some() {
                        agent.settle_between(&step_before).await;
                        agent.tell_dialog(&mut result);
                    }
                    look = changes::look_after(step).or(look);
                    let why = [
                        ("blocked", "something else took the click"),
                        ("challenge", "the page is a bot check or a block page"),
                        ("navigation_error", "the page it led to didn't load"),
                    ]
                    .into_iter()
                    .find(|(key, _)| !result[*key].is_null())
                    .map(|(_, why)| why)
                    .or_else(|| {
                        let answered = matches!(next, Some(BrowserCommand::Dialog { .. }));
                        (self.driver.dialogs.held().is_some() && next.is_some() && !answered)
                            .then_some("a dialog opened: answer it with browser_dialog")
                    });
                    done.push(json!({ "step": i + 1, "action": step.action(), "result": result }));
                    if let Some(why) = why {
                        if next.is_some() || !result_is_ok(&done) {
                            stopped = Some(why.to_owned());
                        }
                        break;
                    }
                }
            }
        }
        let ran = done.len();
        let mut result = json!({ "steps": done, "total": steps.len() });
        if let Some(why) = stopped {
            let failed = result_is_ok(result["steps"].as_array().map_or(&[], Vec::as_slice));
            // The step that failed has no result; one that was blocked has.
            let at = if failed { ran + 1 } else { ran };
            result["stopped"] = json!({
                "step": at,
                "action": steps.get(at - 1).map(label),
                "why": why,
            });
            result["not_run"] = steps
                .iter()
                .enumerate()
                .skip(at)
                .map(|(i, step)| json!(format!("{}. {}", i + 1, label(step))))
                .collect();
        }
        let look = look.unwrap_or_default();
        Ok(self.with_changes(&before, look, result).await)
    }
}

/// Whether the last step that has a result went as asked.
fn result_is_ok(done: &[Value]) -> bool {
    done.last().is_none_or(|step| {
        ["blocked", "challenge", "navigation_error"]
            .iter()
            .all(|key| step["result"][*key].is_null())
    })
}

#[cfg(test)]
mod tests {
    use super::super::automation::{AGENT_PAGE_SIZE, DriveOptions};
    use super::super::{Pages, Which};
    use loft_page_script::BrowserCommand;
    use loft_protocol::ThreadId;
    use serde_json::{Value, json};
    use std::time::Instant;

    /// What a plain tool call says and refuses, against a real browser:
    /// `cargo test -p loft-core pages::batch -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "starts a real browser"]
    async fn live_tools_say_what_changed_and_refuse_what_a_person_could_not_do() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("records.html");
        std::fs::write(&file, include_str!("testdata/records.html")).unwrap();
        let (bus, _heard) = tokio::sync::broadcast::channel(1024);
        let pages = Pages::default();
        let (width, height, scale) = AGENT_PAGE_SIZE;
        let page = pages
            .open(
                ThreadId::new(),
                Which::Current,
                None,
                width,
                height,
                scale,
                None,
                &dir.path().join("profile"),
                bus,
            )
            .await
            .unwrap();
        let options = DriveOptions {
            any_local_file: true,
            tool: true,
            ..DriveOptions::default()
        };
        let run = async |command: Value| {
            let command: BrowserCommand = serde_json::from_value(command).unwrap();
            pages
                .drive_with(&page.id, command, &options)
                .await
                .map_err(|e| e.to_string())
        };
        let changes = async |command: Value| {
            let result = run(command).await.unwrap();
            result["changes"].as_str().unwrap().to_owned()
        };
        let eval = async |script: &str| {
            run(json!({ "action": "eval", "script": script }))
                .await
                .unwrap()
        };

        // Arriving answers with the page itself.
        let arrived = changes(json!({ "action": "navigate", "url": file })).await;
        assert!(arrived.contains("# Records"), "{arrived}");

        // One row's button, by words in the row; never the next row's.
        let edited =
            changes(json!({ "action": "click", "selector": "text=Edit", "within": "Contoso Ltd" }))
                .await;
        assert!(edited.contains("+ Editing Contoso Ltd"), "{edited}");
        for (within, why) in [("Contoso", "fits"), ("Fabrikam", "nothing matches")] {
            let refused =
                run(json!({ "action": "click", "selector": "text=Edit", "within": within }))
                    .await
                    .unwrap_err();
            assert!(refused.contains(why), "{refused}");
        }
        let refused = run(json!({ "action": "click", "selector": "text=Edit" }))
            .await
            .unwrap_err();
        assert!(refused.contains("matches 2 elements"), "{refused}");
        assert_eq!(eval("window.edits").await, 1);

        let idle = changes(json!({ "action": "click", "selector": "#idle" })).await;
        assert!(!idle.contains("+ "), "{idle}");
        let idle = changes(json!({ "action": "click", "selector": "#idle" })).await;
        assert_eq!(idle, "Nothing changed on the page.");

        // A target that comes later is waited for; one that doesn't is an
        // error that says where the page is and what is there instead.
        run(json!({ "action": "click", "selector": "#soon" }))
            .await
            .unwrap();
        let late = changes(json!({ "action": "click", "selector": "text=Late one" })).await;
        assert!(late.contains("Late one pressed"), "{late}");
        let started = Instant::now();
        let missing = run(json!({ "action": "click", "selector": "text=Late two" }))
            .await
            .unwrap_err();
        assert!(started.elapsed().as_secs_f64() > 2.9, "{missing}");
        assert!(
            missing.contains("records.html") && missing.contains("button \"Late one pressed\""),
            "{missing}"
        );

        // Under something else: not clicked, not typed into; and a batch
        // ends there, saying what it didn't run.
        let stopped = run(json!({ "action": "batch", "steps": [
            { "action": "fill", "selector": "label=Name", "value": "Ada" },
            { "action": "click", "selector": "#below" },
            { "action": "press", "key": "Enter" },
        ] }))
        .await
        .unwrap();
        assert_eq!(stopped["stopped"]["step"], 2, "{stopped}");
        let why = stopped["stopped"]["why"].as_str().unwrap();
        assert!(
            why.contains("Please wait") && why.contains("button \"Dismiss\""),
            "{why}"
        );
        assert_eq!(stopped["not_run"], json!(["3. press Enter"]));
        for action in ["type", "fill"] {
            let covered = run(json!({
                "action": action, "selector": "#under", "text": "x", "value": "x"
            }))
            .await
            .unwrap_err();
            assert!(covered.contains("nothing was typed"), "{covered}");
        }
        assert_eq!(
            eval("[who.value, under.value, window.pressedBelow ?? null]").await,
            json!(["Ada", "", null])
        );
        let slid = run(json!({ "action": "click", "selector": "#slide" }))
            .await
            .unwrap();
        assert!(
            slid["blocked"]
                .as_str()
                .unwrap_or_default()
                .contains("A sudden offer"),
            "{slid}"
        );
        eval("cover.remove()").await;

        // One bad step and none of them runs.
        let checked = run(json!({ "action": "batch", "steps": [
            { "action": "fill", "selector": "#who", "value": "Eve" },
            { "action": "click", "ref_id": 9999 },
            { "action": "press", "key": "Entre" },
        ] }))
        .await
        .unwrap_err();
        assert!(
            checked.contains("step 2") && checked.contains("step 3") && !checked.contains("step 1"),
            "{checked}"
        );
        assert_eq!(eval("who.value").await, "Ada");

        // A password shows nowhere, though the page itself repeats it.
        let told = run(json!({ "action": "batch", "steps": [
            { "action": "fill", "selector": "#pw", "value": "Paper-Trail-2291" },
            { "action": "click", "selector": "#echo" },
            { "action": "snapshot", "full": true },
        ] }))
        .await
        .unwrap()
        .to_string();
        assert!(told.contains("You typed [hidden]"), "{told}");
        assert!(!told.contains("Paper-Trail"), "{told}");

        // A repeat snapshot is what changed.
        run(json!({ "action": "snapshot" })).await.unwrap();
        eval("editing.textContent = 'By hand'").await;
        let again = run(json!({ "action": "snapshot" })).await.unwrap();
        let again = again["snapshot"].as_str().unwrap();
        assert!(
            again.contains("+ By hand") && !again.contains("Fabrikam"),
            "{again}"
        );
        let whole = run(json!({ "action": "snapshot", "full": true }))
            .await
            .unwrap();
        assert!(whole["snapshot"].as_str().unwrap().contains("Fabrikam"));
    }
}

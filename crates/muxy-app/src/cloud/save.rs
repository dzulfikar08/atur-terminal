//! Saving the automation form without undoing anyone else's change, and
//! without leaving on an automation the cloud only half took.

use muxy_ui::tr;
use serde_json::{Value, json};

use super::api::{Api, ApiError};
use super::automation::{self, Automation, Features};

/// What came of a save.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Saved {
    /// The cloud's reply, and what the user still has to be told.
    Done {
        reply: Value,
        problem: Option<String>,
    },
    /// Nothing was sent: these fields changed elsewhere too.
    Conflict(String),
}

/// Sends the form: `body` to the automation `was` of the form, or as a new
/// one. Blocks.
pub(crate) fn save(api: &Api, was: Option<&Automation>, body: &Value) -> Result<Saved, ApiError> {
    let newer = body["worktree"].is_object() || body["config"]["kind"] == "interval";
    // Asked right before writing: the cloud may have been rolled back.
    if newer && !Features::from_list(&api.automations()?).take(body) {
        return Err(ApiError::Failed(
            tr!("Atur Cloud doesn't have this yet; nothing was saved").to_string(),
        ));
    }
    let Some(was) = was else {
        return create(api, body, newer);
    };
    let fresh = api.automation(&was.id)?;
    let Some(now) = Automation::from_json(&fresh["automation"]) else {
        return Err(ApiError::Failed(
            tr!("Atur didn't answer with the automation; nothing was saved").to_string(),
        ));
    };
    let conflicts = changed_elsewhere(was, &now, body);
    if !conflicts.is_empty() {
        return Ok(Saved::Conflict(
            tr!(
                "Changed on the web or phone since you opened this: %@. Nothing was saved; open it again.",
                &conflicts.join(", ")
            )
            .to_string(),
        ));
    }
    let reply = api.update(&was.id, body)?;
    let problem = dropped(api, &reply["automation"], body);
    Ok(Saved::Done { reply, problem })
}

/// A new one that needs an interval or a worktree is made off, and turned on
/// only once the reply shows the cloud kept it.
fn create(api: &Api, body: &Value, newer: bool) -> Result<Saved, ApiError> {
    let mut sent = body.clone();
    if newer {
        sent["enabled"] = json!(false);
    }
    let mut reply = api.create(&sent)?;
    let mut problem = dropped(api, &reply["automation"], body);
    if newer
        && problem.is_none()
        && let Some(id) = reply["automation"]["id"].as_str().map(str::to_owned)
    {
        match api.update(&id, &json!({ "enabled": true })) {
            Ok(enabled) => reply["automation"] = enabled["automation"].clone(),
            Err(error) => {
                problem = Some(
                    tr!(
                        "It was created but couldn't be turned on: %@",
                        error.to_string()
                    )
                    .to_string(),
                );
            }
        }
    }
    Ok(Saved::Done { reply, problem })
}

/// Switches off an automation whose reply lacks what `body` asked for, and
/// says what happened.
fn dropped(api: &Api, automation: &Value, body: &Value) -> Option<String> {
    let lost = automation::not_kept(automation, body)?;
    let name = automation["name"].as_str().unwrap_or_default();
    let id = automation["id"].as_str().unwrap_or_default();
    let paused = if automation["enabled"] == false {
        Ok(())
    } else {
        api.update(id, &json!({ "enabled": false })).map(drop)
    };
    Some(match paused {
        Ok(()) => tr!(
            "Atur Cloud didn't keep %@ for “%@”. It is off; don't turn it on.",
            &lost,
            name
        )
        .to_string(),
        Err(error) => tr!(
            "Atur Cloud didn't keep %@ for “%@” (%@), and turning it off failed: %@. It may still be on.",
            &lost,
            name,
            id,
            error.to_string()
        )
        .to_string(),
    })
}

/// The fields `body` changes that are no longer what the form was opened
/// with, and aren't what it wants either. Machine, project, worktree and
/// destination hang together: none is sent over another's change.
pub(crate) fn changed_elsewhere(was: &Automation, now: &Automation, body: &Value) -> Vec<String> {
    let anchorless = |config: &Value| {
        let mut config = config.clone();
        if let Some(config) = config.as_object_mut() {
            config.remove("anchor");
        }
        config
    };
    let place = ["machine", "project", "worktree", "destination"]
        .iter()
        .any(|key| body.get(key).is_some());
    let edited = |key: &str| body.get(key).is_some();
    let fields = [
        (tr!("name"), edited("name"), was.name != now.name),
        (tr!("machine"), place, was.machine != now.machine),
        (tr!("project"), place, was.project != now.project),
        (
            tr!("where runs go"),
            place || edited("thread"),
            was.continues != now.continues,
        ),
        (tr!("thread"), edited("thread"), was.thread != now.thread),
        (
            tr!("worktree"),
            edited("worktree"),
            was.worktree != now.worktree,
        ),
        (tr!("agent"), edited("agent"), was.agent != now.agent),
        (tr!("model"), edited("model"), was.model != now.model),
        (tr!("access"), edited("access"), was.access != now.access),
        (tr!("prompt"), edited("prompt"), was.prompt != now.prompt),
        (
            tr!("schedule"),
            edited("config"),
            anchorless(&was.config) != anchorless(&now.config),
        ),
    ];
    fields
        .into_iter()
        .filter(|(_, edited, changed)| *edited && *changed)
        .map(|(name, ..)| name.to_string())
        .collect()
}

#[cfg(test)]
mod tests;

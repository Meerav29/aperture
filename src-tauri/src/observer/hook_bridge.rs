//! Optional, fail-open observation bridge. Provider settings are never written.
//! Only allowlisted metadata reaches the Aperture-owned spool; prompts and tool
//! arguments are discarded. Each complete event is published by atomic rename.
use super::{
    model::{Session, SessionStatus},
    state::Store,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_INPUT: u64 = 1024 * 1024;
/// Wall-clock budget for one `aperture-hook collect` run, after which the helper
/// exits 0 silently and the event is dropped. Hooks run synchronously, so a
/// stalled stdin or inbox write would otherwise stall the agent's turn.
/// Provisional (docs/autopilot/decisions.md): kept under the one-second hook
/// `timeout` that `config` prints, until real helper latency is measured.
pub const COLLECT_BUDGET: Duration = Duration::from_millis(750);
#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    version: u8,
    provider: String,
    session_id: String,
    event: String,
    at: DateTime<Utc>,
    tool: Option<String>,
    #[serde(default)]
    tool_use_id: Option<String>,
}

pub fn inbox() -> Option<PathBuf> {
    std::env::var_os("APERTURE_HOOK_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_local_dir().map(|p| p.join("Aperture").join("hook-events")))
}

fn events(provider: &str) -> io::Result<Vec<&'static str>> {
    let mut events = vec![
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PermissionRequest",
        "PostToolUse",
        "Stop",
        "SessionEnd",
    ];
    match provider {
        "claude_code" => events.extend(["PostToolUseFailure", "StopFailure"]),
        "codex" => events.push("Interrupt"),
        _ => return Err(io::Error::other("expected claude_code or codex")),
    }
    Ok(events)
}

/// Print only a snippet; a human merges these handlers into existing settings.
/// Reject shell metacharacters rather than embedding an unsafe executable path.
pub fn config(provider: &str, executable: &Path) -> io::Result<Value> {
    let path = executable
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF8 executable path"))?;
    if path
        .chars()
        .any(|c| c.is_control() || "\"'`$%&|<>^!".contains(c))
    {
        return Err(io::Error::other(
            "executable path contains shell metacharacters; move the helper to a simple path",
        ));
    }
    let command = format!("\"{}\" collect {provider}", path.replace('\\', "/"));
    let mut hooks = serde_json::Map::new();
    for event in events(provider)? {
        hooks.insert(
            event.into(),
            json!([{"hooks":[{"type":"command","command":command,"timeout":1}]}]),
        );
    }
    Ok(json!({"hooks": hooks}))
}

pub fn collect(provider: &str, input: impl Read, root: &Path) -> io::Result<()> {
    let supported = events(provider)?;
    let mut bytes = Vec::new();
    input.take(MAX_INPUT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INPUT {
        return Err(io::Error::other("oversized hook input"));
    }
    let v: Value = serde_json::from_slice(&bytes)?;
    // Providers may use the parent session ID for child hooks. Never let a child
    // finish or block its parent's lifecycle.
    if v.get("agent_id").is_some_and(|v| !v.is_null())
        || v.get("agent_transcript_path").is_some_and(|v| !v.is_null())
        || v["isSidechain"].as_bool() == Some(true)
        || v["transcript_path"]
            .as_str()
            .is_some_and(|p| p.replace('\\', "/").contains("/subagents/"))
    {
        return Ok(());
    }
    let id = v["session_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("invalid session ID"))?;
    let event = v["hook_event_name"]
        .as_str()
        .filter(|s| supported.contains(s))
        .ok_or_else(|| io::Error::other("unsupported hook event"))?;
    let record = Event {
        version: 1,
        provider: provider.into(),
        session_id: id.into(),
        event: event.into(),
        at: Utc::now(),
        tool: v["tool_name"]
            .as_str()
            .map(|s| s.chars().filter(|c| !c.is_control()).take(80).collect()),
        tool_use_id: v["tool_use_id"]
            .as_str()
            .filter(|s| valid_id(s))
            .map(str::to_owned),
    };
    std::fs::create_dir_all(root)?;
    // Soft cap (concurrent helpers can briefly exceed it). Fail open when the
    // app has been closed long enough to fill its spool; never fill the disk.
    if std::fs::read_dir(root)?.take(4096).count() >= 4096 {
        return Err(io::Error::other("hook spool full"));
    }
    // No provider-controlled text is used in paths; PID plus timestamp is unique
    // across independently launched helper processes.
    let name = format!(
        "aperture-v1-{}-{}",
        record.at.timestamp_nanos_opt().unwrap_or_default(),
        std::process::id()
    );
    let temp = root.join(format!("{name}.tmp"));
    let ready = root.join(format!("{name}.json"));
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    file.write_all(&serde_json::to_vec(&record)?)?;
    drop(file);
    std::fs::rename(temp, ready)
}

/// Drain only Aperture's ready spool records. A missing inbox means not enabled.
/// Return per-provider observations, plus read errors, for integration health.
pub fn poll(root: &Path, store: &mut Store) -> usize {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return 0,
        Err(_) => return 1,
    };
    let mut errors = 0;
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry)
                if entry.file_type().map(|t| t.is_file()).unwrap_or(false)
                    && entry.file_name().to_str().is_some_and(owned_name) =>
            {
                paths.push(entry.path())
            }
            Err(_) => errors += 1,
            _ => {}
        }
    }
    paths.sort();
    for path in paths.into_iter().take(512) {
        let read = std::fs::File::open(&path).and_then(|f| {
            let mut bytes = Vec::new();
            f.take(4097).read_to_end(&mut bytes)?;
            if bytes.len() > 4096 {
                return Err(io::Error::other("oversized spool record"));
            }
            serde_json::from_slice::<Event>(&bytes).map_err(io::Error::other)
        });
        match read {
            Ok(event)
                if event.version == 1
                    && valid_id(&event.session_id)
                    && (0..86400).contains(&(Utc::now() - event.at).num_seconds()) =>
            {
                apply(store, event)
            }
            Ok(_) => errors += 1,
            Err(_) => errors += 1,
        }
        if std::fs::remove_file(&path).is_err() {
            errors += 1;
        }
    }
    errors
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}

fn owned_name(name: &str) -> bool {
    name.strip_prefix("aperture-v1-")
        .and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|s| {
            s.split_once('-').is_some_and(|(at, pid)| {
                !at.is_empty()
                    && !pid.is_empty()
                    && at.bytes().all(|c| c.is_ascii_digit())
                    && pid.bytes().all(|c| c.is_ascii_digit())
            })
        })
}

/// Name a request that is still pending as what the session is blocked on.
fn show_pending(s: &mut Session, p: &Pending) {
    s.blocked_on = p.tool.clone();
    (s.attention, s.activity) = if p.question {
        ("explicit_input".into(), Some("Question requested".into()))
    } else {
        (
            "permission".into(),
            Some("Permission requested; confirm in original app".into()),
        )
    };
}

/// What a transcript's results did to a blocked session's questions.
pub(super) enum Answered {
    /// No tracked question was answered.
    None,
    /// One was, but another request is still pending and is now shown.
    Partly,
    /// One was, and nothing else is pending.
    Fully,
}

/// Remove the questions that `ids` answer. Permissions are left alone: only a
/// matching hook or the end of the turn resolves those.
pub(super) fn answer_questions(
    pending: Option<&mut Vec<Pending>>,
    s: &mut Session,
    ids: &[String],
) -> Answered {
    let Some(pending) = pending else {
        return Answered::None;
    };
    let before = pending.len();
    pending.retain(|p| !(p.question && ids.contains(&p.id)));
    if pending.len() == before {
        return Answered::None;
    }
    match pending.last() {
        Some(p) => {
            show_pending(s, p);
            Answered::Partly
        }
        None => Answered::Fully,
    }
}

/// One unresolved permission or question request, in arrival order per session.
pub(crate) struct Pending {
    id: String,
    tool: Option<String>,
    question: bool,
}

/// Record a request; a repeated ID moves to the end rather than duplicating.
pub(super) fn push_pending(
    all: &mut std::collections::HashMap<String, Vec<Pending>>,
    key: String,
    id: Option<String>,
    tool: Option<String>,
    question: bool,
) {
    let id = id.unwrap_or_default();
    let pending = all.entry(key).or_default();
    // Requests without an ID cannot be told apart, so each one is kept.
    pending.retain(|p| p.id.is_empty() || p.id != id);
    pending.push(Pending { id, tool, question });
}

/// A tool call whose `PreToolUse` was seen and whose result was not.
pub(crate) struct Call {
    id: String,
    tool: Option<String>,
}

/// Follow tool calls by ID. A `PermissionRequest` may arrive without a
/// `tool_use_id` (Codex's hook reference lists none for it), while the
/// `PreToolUse` before it is documented to carry one.
fn track_call(calls: &mut std::collections::HashMap<String, Vec<Call>>, key: &str, e: &Event) {
    let Some(id) = &e.tool_use_id else { return };
    let started = e.event == "PreToolUse";
    if !started && !is_tool_result(&e.event) {
        return;
    }
    let open = calls.entry(key.to_owned()).or_default();
    open.retain(|c| &c.id != id);
    if started {
        open.push(Call {
            id: id.clone(),
            tool: e.tool.clone(),
        });
    }
}

/// The ID of the only open call to `tool`. With several open the request could
/// belong to any of them, so none is chosen.
fn only_open_call(calls: Option<&Vec<Call>>, tool: Option<&str>) -> Option<String> {
    let mut same = calls?.iter().filter(|c| c.tool.as_deref() == tool);
    let id = same.next()?.id.clone();
    same.next().is_none().then_some(id)
}

fn is_tool_result(event: &str) -> bool {
    matches!(event, "PostToolUse" | "PostToolUseFailure")
}

/// Whether a tool result resolves a request of a blocked session, removing it
/// from `pending`. An ID must match exactly. Tool names are weaker evidence,
/// used only when there is no ID to compare: neither side has one, or nothing
/// is tracked because the session was restored after a restart.
fn resolves_request(
    pending: Option<&mut Vec<Pending>>,
    blocked_on: Option<&str>,
    id: Option<&str>,
    tool: Option<&str>,
) -> bool {
    let Some(pending) = pending.filter(|p| !p.is_empty()) else {
        // The passive adapter stores its question as "Tool: <name>".
        let waiting = blocked_on.map(|b| b.strip_prefix("Tool: ").unwrap_or(b));
        return tool.is_some() && waiting == tool;
    };
    let found = match id {
        Some(id) => pending.iter().position(|p| p.id == id),
        None => pending
            .iter()
            .position(|p| p.id.is_empty() && tool.is_some() && p.tool.as_deref() == tool),
    };
    found.map(|i| pending.remove(i)).is_some()
}

fn apply(store: &mut Store, e: Event) {
    if e.version != 1
        || !valid_id(&e.session_id)
        || e.at > Utc::now()
        || !events(&e.provider).is_ok_and(|v| v.contains(&e.event.as_str()))
    {
        return;
    }
    let key = format!("{}:{}", e.provider, e.session_id);
    store
        .hook_activity
        .entry(e.provider.clone())
        .and_modify(|at| *at = (*at).max(e.at))
        .or_insert(e.at);
    track_call(&mut store.hook_calls, &key, &e);
    let s = store.sessions.entry(key.clone()).or_insert_with(|| {
        let mut s = Session::new(key.clone(), String::new(), e.at);
        s.provider = e.provider;
        s.native_id = e.session_id;
        s
    });
    if e.at < s.last_event_at {
        return;
    }
    let is_question = e.tool.as_deref().is_some_and(|t| {
        matches!(
            t,
            "AskUserQuestion"
                | "request_user_input"
                | "functions.request_user_input"
                | "functions.request_user_input_async"
        )
    });
    let was_blocked = s.status == SessionStatus::Blocked;
    // Activity that leaves an older request in place says nothing about that
    // request, so it must not make the alert look recent again.
    if was_blocked && e.event == "PreToolUse" && !is_question {
        return;
    }
    if was_blocked
        && is_tool_result(&e.event)
        && !resolves_request(
            store.hook_pending.get_mut(&key),
            s.blocked_on.as_deref(),
            e.tool_use_id.as_deref(),
            e.tool.as_deref(),
        )
    {
        return;
    }
    s.last_event_at = e.at;
    let age = (Utc::now() - e.at).num_seconds();
    s.live = (0..=60).contains(&age);
    s.observation = if s.live { "recent" } else { "history_only" }.into();
    if was_blocked && is_tool_result(&e.event) {
        let pending = store.hook_pending.get(&key).map_or(&[][..], Vec::as_slice);
        // Still blocked: name the newest request that is actually pending.
        if let Some(p) = pending.last() {
            show_pending(s, p);
            return;
        }
    }
    match e.event.as_str() {
        "PermissionRequest" => {
            let id = e
                .tool_use_id
                .clone()
                .or_else(|| only_open_call(store.hook_calls.get(&key), e.tool.as_deref()));
            push_pending(&mut store.hook_pending, key, id, e.tool.clone(), false);
            s.status = SessionStatus::Blocked;
            s.attention = "permission".into();
            s.blocked_on = e.tool.clone();
            s.activity = Some("Permission requested; confirm in original app".into());
        }
        "PreToolUse" if is_question => {
            push_pending(
                &mut store.hook_pending,
                key,
                e.tool_use_id.clone(),
                e.tool.clone(),
                true,
            );
            s.status = SessionStatus::Blocked;
            s.attention = "explicit_input".into();
            s.blocked_on = e.tool;
            s.activity = Some("Question requested".into());
        }
        name => {
            store.hook_pending.remove(&key);
            if name != "PreToolUse" && !is_tool_result(name) {
                store.hook_calls.remove(&key);
            }
            s.attention = "unknown".into();
            s.blocked_on = None;
            let (status, activity) = match name {
                "Stop" => (SessionStatus::Idle, "Turn complete"),
                "Interrupt" => (SessionStatus::Idle, "Turn interrupted"),
                "SessionEnd" => (SessionStatus::Ended, "Session ended"),
                "SessionStart" => (SessionStatus::Unknown, "Session started"),
                "StopFailure" => (SessionStatus::Errored, "Turn failed"),
                "PostToolUseFailure" => {
                    (SessionStatus::Working, "Tool failed; session may continue")
                }
                "PostToolUse" => (SessionStatus::Working, "Tool returned"),
                _ => (SessionStatus::Working, "Working"),
            };
            s.status = status;
            if status == SessionStatus::Errored {
                s.attention = "error".into();
            }
            s.activity = Some(activity.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(provider: &str, name: &str, tool: &str) -> Event {
        Event {
            version: 1,
            provider: provider.into(),
            session_id: "same".into(),
            event: name.into(),
            at: Utc::now(),
            tool: Some(tool.into()),
            tool_use_id: Some(tool.into()),
        }
    }
    #[test]
    fn attention_is_provider_qualified_and_unrelated_tool_does_not_clear_it() {
        let mut store = Store::default();
        for provider in ["claude_code", "codex"] {
            apply(&mut store, event(provider, "PermissionRequest", "Bash"));
        }
        apply(&mut store, event("codex", "PostToolUse", "Read"));
        assert_eq!(store.sessions["codex:same"].attention, "permission");
        apply(&mut store, event("codex", "PostToolUse", "Bash"));
        assert_eq!(store.sessions["codex:same"].status, SessionStatus::Working);
        assert_eq!(
            store.sessions["claude_code:same"].status,
            SessionStatus::Blocked
        );
        apply(&mut store, event("claude_code", "Stop", ""));
        assert_eq!(store.sessions["claude_code:same"].blocked_on, None);
    }
    #[test]
    fn collector_redacts_payload_and_ignores_children() {
        let root = std::env::temp_dir().join(format!("aperture-hook-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let payload = json!({"session_id":"same","hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"SECRET"},"prompt":"SECRET","cwd":"SECRET"});
        collect("codex", payload.to_string().as_bytes(), &root).unwrap();
        let path = std::fs::read_dir(&root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(!std::fs::read_to_string(path).unwrap().contains("SECRET"));
        let mut child = payload;
        child["agent_id"] = json!("child");
        collect("claude_code", child.to_string().as_bytes(), &root).unwrap();
        let mut store = Store::default();
        assert_eq!(poll(&root, &mut store), 0);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn config_is_metadata_only_and_rejects_unsafe_paths() {
        let value = config(
            "codex",
            Path::new("C:/Program Files/Aperture/aperture-hook.exe"),
        )
        .unwrap();
        assert!(value["hooks"].get("PermissionRequest").is_some());
        assert!(value["hooks"].get("Notification").is_none());
        assert!(config("codex", Path::new("C:/bad$path/helper.exe")).is_err());
        assert!(config("unknown", Path::new("/helper")).is_err());
    }

    #[test]
    fn missing_ids_and_same_name_concurrent_results_do_not_resolve_permission() {
        let mut store = Store::default();
        let mut permission = event("codex", "PermissionRequest", "Bash");
        permission.tool_use_id = None;
        apply(&mut store, permission);
        apply(&mut store, event("codex", "PostToolUse", "Bash"));
        assert_eq!(store.sessions["codex:same"].status, SessionStatus::Blocked);
        let permission = event("codex", "PermissionRequest", "Bash");
        apply(&mut store, permission);
        let mut unrelated = event("codex", "PostToolUse", "Bash");
        unrelated.tool_use_id = Some("different-call".into());
        apply(&mut store, unrelated);
        assert_eq!(store.sessions["codex:same"].status, SessionStatus::Blocked);
    }

    fn permission_without_id(provider: &str, tool: &str) -> Event {
        let mut e = event(provider, "PermissionRequest", tool);
        e.tool_use_id = None;
        e
    }

    fn call(provider: &str, name: &str, tool: &str, id: &str) -> Event {
        let mut e = event(provider, name, tool);
        e.tool_use_id = Some(id.into());
        e
    }

    #[test]
    fn a_permission_without_an_id_is_resolved_by_the_call_it_belongs_to() {
        for provider in ["claude_code", "codex"] {
            let key = format!("{provider}:same");
            let mut store = Store::default();
            apply(&mut store, call(provider, "PreToolUse", "Bash", "1"));
            apply(&mut store, permission_without_id(provider, "Bash"));
            assert_eq!(store.sessions[&key].status, SessionStatus::Blocked);
            apply(&mut store, call(provider, "PostToolUse", "Bash", "other"));
            assert_eq!(store.sessions[&key].status, SessionStatus::Blocked);
            apply(&mut store, call(provider, "PostToolUse", "Bash", "1"));
            let s = &store.sessions[&key];
            assert_eq!(s.status, SessionStatus::Working);
            assert_eq!(s.attention, "unknown");
            assert_eq!(s.blocked_on, None);
        }
    }

    #[test]
    fn a_permission_that_could_belong_to_two_open_calls_is_not_guessed() {
        let mut store = Store::default();
        apply(&mut store, call("codex", "PreToolUse", "Bash", "1"));
        apply(&mut store, call("codex", "PreToolUse", "Bash", "2"));
        apply(&mut store, permission_without_id("codex", "Bash"));
        apply(&mut store, call("codex", "PostToolUse", "Bash", "2"));
        assert_eq!(store.sessions["codex:same"].status, SessionStatus::Blocked);
        // Calls from an earlier turn do not make the next one ambiguous.
        apply(&mut store, event("codex", "Stop", ""));
        apply(&mut store, call("codex", "PreToolUse", "Bash", "3"));
        apply(&mut store, permission_without_id("codex", "Bash"));
        apply(&mut store, call("codex", "PostToolUse", "Bash", "3"));
        assert_eq!(store.sessions["codex:same"].status, SessionStatus::Working);
    }

    #[test]
    fn results_without_ids_resolve_one_request_for_the_same_tool() {
        let mut store = Store::default();
        let result = |tool: &str| {
            let mut e = event("codex", "PostToolUse", tool);
            e.tool_use_id = None;
            e
        };
        apply(&mut store, permission_without_id("codex", "Bash"));
        apply(&mut store, permission_without_id("codex", "Edit"));
        apply(&mut store, result("Read"));
        assert_eq!(
            store.sessions["codex:same"].blocked_on.as_deref(),
            Some("Edit")
        );
        apply(&mut store, result("Edit"));
        let s = &store.sessions["codex:same"];
        assert_eq!(s.status, SessionStatus::Blocked);
        assert_eq!(s.blocked_on.as_deref(), Some("Bash"));
        apply(&mut store, result("Bash"));
        assert_eq!(store.sessions["codex:same"].status, SessionStatus::Working);
    }

    fn restored(attention: &str, blocked_on: &str) -> Store {
        let at = Utc::now() - chrono::Duration::minutes(5);
        let mut s = Session::new("claude_code:same".into(), String::new(), at);
        s.status = SessionStatus::Blocked;
        s.attention = attention.into();
        s.blocked_on = Some(blocked_on.into());
        s.observation = "recent".into();
        let mut store = Store::default();
        store.restore_summaries(vec![s], Utc::now(), chrono::Duration::days(1));
        store
    }

    #[test]
    fn a_restored_request_is_cleared_by_a_result_from_the_same_tool() {
        for (attention, blocked_on, tool) in [
            ("permission", "Bash", "Bash"),
            ("explicit_input", "AskUserQuestion", "AskUserQuestion"),
            ("explicit_input", "Tool: AskUserQuestion", "AskUserQuestion"),
        ] {
            for name in ["PostToolUse", "PostToolUseFailure"] {
                let mut store = restored(attention, blocked_on);
                apply(&mut store, call("claude_code", name, tool, "1"));
                let s = &store.sessions["claude_code:same"];
                assert_eq!(s.status, SessionStatus::Working, "{blocked_on} {name}");
                assert_eq!(s.attention, "unknown");
                assert_eq!(s.blocked_on, None);
            }
        }
    }

    #[test]
    fn activity_that_does_not_resolve_a_request_does_not_make_it_look_recent() {
        let mut store = restored("permission", "Bash");
        let before = store.sessions["claude_code:same"].last_event_at;
        for name in ["PreToolUse", "PostToolUse", "PostToolUseFailure"] {
            apply(&mut store, call("claude_code", name, "Read", "1"));
            let s = &store.sessions["claude_code:same"];
            assert_eq!(s.status, SessionStatus::Blocked);
            assert_eq!(s.attention, "permission");
            assert_eq!(s.observation, "stale");
            assert!(!s.live);
            assert_eq!(s.last_event_at, before);
        }
    }

    #[test]
    fn concurrent_permissions_require_all_ids_and_errors_need_attention() {
        let mut store = Store::default();
        apply(&mut store, event("codex", "PermissionRequest", "A"));
        apply(&mut store, event("codex", "PermissionRequest", "B"));
        apply(&mut store, event("codex", "PostToolUse", "B"));
        assert_eq!(store.sessions["codex:same"].attention, "permission");
        apply(&mut store, event("codex", "PostToolUse", "A"));
        assert_eq!(store.sessions["codex:same"].status, SessionStatus::Working);
        apply(&mut store, event("claude_code", "StopFailure", ""));
        assert_eq!(store.sessions["claude_code:same"].attention, "error");
    }

    #[test]
    fn resolving_the_newest_of_two_requests_names_the_one_still_pending() {
        let mut store = Store::default();
        apply(
            &mut store,
            event("claude_code", "PermissionRequest", "Bash"),
        );
        apply(
            &mut store,
            event("claude_code", "PreToolUse", "AskUserQuestion"),
        );
        apply(
            &mut store,
            event("claude_code", "PostToolUse", "AskUserQuestion"),
        );
        let s = &store.sessions["claude_code:same"];
        assert_eq!(s.status, SessionStatus::Blocked);
        assert_eq!(s.blocked_on.as_deref(), Some("Bash"));
        assert_eq!(s.attention, "permission");
        apply(&mut store, event("claude_code", "PostToolUse", "Bash"));
        let s = &store.sessions["claude_code:same"];
        assert_eq!(s.status, SessionStatus::Working);
        assert_eq!(s.blocked_on, None);
    }

    #[test]
    fn resolving_an_older_request_keeps_naming_the_newer_pending_one() {
        let mut store = Store::default();
        apply(&mut store, event("codex", "PermissionRequest", "A"));
        apply(&mut store, event("codex", "PermissionRequest", "B"));
        apply(&mut store, event("codex", "PostToolUse", "A"));
        assert_eq!(
            store.sessions["codex:same"].blocked_on.as_deref(),
            Some("B")
        );
    }

    #[test]
    fn invalid_future_and_oversize_spool_preserve_unowned_files() {
        let root =
            std::env::temp_dir().join(format!("aperture-hook-negative-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("unrelated.json"), b"preserve").unwrap();
        let mut future = event("codex", "PermissionRequest", "Bash");
        future.at = Utc::now() + chrono::Duration::hours(1);
        std::fs::write(
            root.join("aperture-v1-1-1.json"),
            serde_json::to_vec(&future).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("aperture-v1-2-1.json"), b"not json").unwrap();
        std::fs::write(root.join("aperture-v1-3-1.json"), vec![b'x'; 4097]).unwrap();
        let mut invalid = event("codex", "PermissionRequest", "Bash");
        invalid.session_id.clear();
        std::fs::write(
            root.join("aperture-v1-4-1.json"),
            serde_json::to_vec(&invalid).unwrap(),
        )
        .unwrap();
        let mut store = Store::default();
        assert_eq!(poll(&root, &mut store), 4);
        assert!(store.sessions.is_empty());
        assert_eq!(
            std::fs::read(root.join("unrelated.json")).unwrap(),
            b"preserve"
        );
        assert!(collect(
            "codex",
            vec![b'x'; MAX_INPUT as usize + 1].as_slice(),
            &root
        )
        .is_err());
        assert!(collect("codex", b"{}".as_slice(), &root).is_err());
        std::fs::remove_file(root.join("unrelated.json")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}

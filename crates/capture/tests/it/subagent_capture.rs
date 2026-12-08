use jiff::Timestamp;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use wire::capture::CaptureBatchRequest;
use wire::capture::CaptureResult;
use wire::harness::HarnessId;

const PARENT: &str = "55555555-5555-5555-5555-555555555555";
const EXPLORER: &str = "a1b2c3d4e5f60718a";
const WORKFLOW: &str = "a99887766554433ff";

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone, Default)]
struct Gateway {
    seen: Arc<Mutex<HashSet<String>>>,
    batches: Arc<Mutex<Vec<CaptureBatchRequest>>>,
}

#[async_trait]
impl capture::writer::CaptureTransport for Gateway {
    async fn post(&self, body: String) -> Result<CaptureResult, capture::writer::PostError> {
        let batch: CaptureBatchRequest =
            serde_json::from_str(&body).map_err(|error| capture::writer::PostError::Network {
                message: error.to_string(),
            })?;
        let mut seen = self.seen.lock();
        let inserted = batch
            .messages
            .iter()
            .filter(|message| seen.insert(message.event_id.clone()))
            .count();
        self.batches.lock().push(batch);
        Ok(CaptureResult {
            ok: true,
            conversation_id: "conv-1".to_owned(),
            inserted: inserted as u64,
            skipped: 0,
        })
    }
}

impl Gateway {
    fn keys(&self) -> Vec<String> {
        self.batches
            .lock()
            .iter()
            .map(|batch| batch.session_key.clone())
            .collect()
    }

    fn take(&self) -> Vec<CaptureBatchRequest> {
        std::mem::take(&mut *self.batches.lock())
    }
}

fn line(kind: &str, uuid: &str, text: &str, agent: Option<&str>) -> String {
    let content = if kind == "user" {
        format!("\"{text}\"")
    } else {
        format!(r#"[{{"type":"text","text":"{text}"}}]"#)
    };
    let sidechain = agent.map_or(String::new(), |id| {
        format!(r#""isSidechain":true,"agentId":"{id}","#)
    });
    format!(
        r#"{{{sidechain}"type":"{kind}","uuid":"{uuid}","cwd":"/work/demo","timestamp":"2026-10-10T12:00:00.000Z","message":{{"role":"{kind}","content":{content}}}}}"#
    )
}

struct Store {
    home: tempfile::TempDir,
}

impl Store {
    fn new() -> Result<Self, std::io::Error> {
        let home = tempfile::tempdir()?;
        let store = Self { home };
        std::fs::create_dir_all(store.session_dir())?;
        std::fs::write(
            store.parent_transcript(),
            format!(
                "{}\n{}\n",
                line("user", "p1", "split the work", None),
                line("assistant", "p2", "spawning helpers", None)
            ),
        )?;
        Ok(store)
    }

    fn slug(&self) -> PathBuf {
        self.home.path().join(".claude/projects/-work-demo")
    }

    fn session_dir(&self) -> PathBuf {
        self.slug().join(PARENT)
    }

    fn parent_transcript(&self) -> PathBuf {
        self.slug().join(format!("{PARENT}.jsonl"))
    }

    fn agent(directory: &Path, id: &str, meta: &str) -> Result<PathBuf, std::io::Error> {
        std::fs::create_dir_all(directory)?;
        std::fs::write(directory.join(format!("agent-{id}.meta.json")), meta)?;
        let path = directory.join(format!("agent-{id}.jsonl"));
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                line("user", "c1", "find the widget", Some(id)),
                line("assistant", "c2", "found the widget", Some(id))
            ),
        )?;
        Ok(path)
    }

    fn explorer(&self) -> Result<PathBuf, std::io::Error> {
        Self::agent(
            &self.session_dir().join("subagents"),
            EXPLORER,
            r#"{"agentType":"Explore","description":"Locate the widget","toolUseId":"toolu_01"}"#,
        )
    }

    fn workflow_agent(&self) -> Result<PathBuf, std::io::Error> {
        Self::agent(
            &self.session_dir().join("subagents/workflows/wf_1"),
            WORKFLOW,
            r#"{"agentType":"general-purpose","description":"Fan out","toolUseId":"toolu_02"}"#,
        )
    }

    fn hook(
        &self,
        gateway: &Gateway,
    ) -> Result<capture::hook::ClaudeHook<Gateway>, config::ConfigError> {
        let env = environment(self.home.path());
        Ok(capture::hook::ClaudeHook::new(
            writer(self.home.path(), gateway),
            &config::Paths::new(&env)?,
        ))
    }

    fn stdin(&self, event: &str, extra: &str) -> String {
        let path =
            serde_json::to_string(&self.parent_transcript().to_string_lossy()).unwrap_or_default();
        format!(
            r#"{{"session_id":"{PARENT}","transcript_path":{path},"cwd":"/work/demo","hook_event_name":"{event}"{extra}}}"#
        )
    }
}

fn environment(home: &Path) -> config::Environment {
    config::Environment::from_vars([("HOME".to_owned(), home.display().to_string())])
}

fn writer(home: &Path, gateway: &Gateway) -> capture::writer::CaptureWriter<Gateway> {
    capture::writer::CaptureWriter::new(
        gateway.clone(),
        capture::spool::CaptureSpool::new(home.join("spool")),
        None,
        None,
    )
}

fn now() -> Result<Timestamp, jiff::Error> {
    "2026-10-10T12:05:00Z".parse()
}

fn the<'a>(
    batches: &'a [CaptureBatchRequest],
    key: &str,
) -> Result<&'a CaptureBatchRequest, String> {
    batches
        .iter()
        .find(|batch| batch.session_key == key)
        .ok_or_else(|| format!("no batch was posted for {key}"))
}

fn setting<'a>(batch: &'a CaptureBatchRequest, name: &str) -> Option<&'a str> {
    batch.settings.as_ref()?.get(name)?.as_str()
}

#[tokio::test]
async fn a_subagent_stop_captures_the_subagents_own_transcript() -> TestResult {
    let store = Store::new()?;
    store.explorer()?;
    let gateway = Gateway::default();
    let run = store
        .hook(&gateway)?
        .run(
            &store.stdin("SubagentStop", &format!(r#","agent_id":"{EXPLORER}""#)),
            now()?,
            "1791656243919-30e4c5d70",
        )
        .await;
    assert_eq!((run.exit, run.stderr.as_str()), (0, ""));
    let batches = gateway.take();
    let child = the(&batches, &format!("claude-code:{EXPLORER}"))?;
    assert_eq!(child.title.as_deref(), Some("Locate the widget"));
    assert_eq!(setting(child, "parent_session_id"), Some(PARENT));
    assert_eq!(setting(child, "agent_id"), Some(EXPLORER));
    assert_eq!(setting(child, "agent_type"), Some("Explore"));
    assert_eq!(setting(child, "tool_use_id"), Some("toolu_01"));
    assert_eq!(child.finalize, Some(true));
    let rows: Vec<&str> = child
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(rows, ["find the widget", "found the widget"]);
    let prefix = format!("claude-code:{EXPLORER}:");
    assert!(
        child
            .messages
            .iter()
            .all(|message| message.event_id.starts_with(&prefix))
    );
    assert_eq!(batches.len(), 1);
    assert!(
        child
            .session_observation()?
            .is_some_and(|observation| observation.end_key.is_some())
    );
    Ok(())
}

#[tokio::test]
async fn nearby_stops_target_each_named_child_and_a_nested_stop_targets_the_grandchild()
-> TestResult {
    let store = Store::new()?;
    let explorer = store.explorer()?;
    let workflow = store.workflow_agent()?;
    let gateway = Gateway::default();
    let hook = store.hook(&gateway)?;
    for (id, path) in [(EXPLORER, &explorer), (WORKFLOW, &workflow)] {
        let payload = store.stdin(
            "SubagentStop",
            &format!(
                r#","agent_id":"{id}","agent_transcript_path":{},"event_id":"stop-{id}""#,
                serde_json::to_string(&path.to_string_lossy())?
            ),
        );
        assert_eq!(hook.run(&payload, now()?, "invented").await.stderr, "");
        let batches = gateway.take();
        assert_eq!(batches.len(), 1);
        let batch = the(&batches, &format!("claude-code:{id}"))?;
        assert_eq!(
            setting(batch, "last_event_id"),
            Some(format!("stop-{id}").as_str())
        );
    }
    let nested = "anested";
    let path = Store::agent(&store.session_dir().join("subagents"), nested, "{}")?;
    let payload = format!(
        r#"{{"session_id":"{EXPLORER}","transcript_path":{},"agent_id":"{nested}","agent_transcript_path":{},"hook_event_name":"SubagentStop"}}"#,
        serde_json::to_string(&explorer.to_string_lossy())?,
        serde_json::to_string(&path.to_string_lossy())?
    );
    assert_eq!(hook.run(&payload, now()?, "invented").await.stderr, "");
    let batches = gateway.take();
    assert_eq!(batches.len(), 1);
    let batch = the(&batches, &format!("claude-code:{nested}"))?;
    assert_eq!(setting(batch, "parent_session_id"), Some(EXPLORER));
    assert!(
        batch
            .session_observation()?
            .and_then(|end| end.end_key)
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn conflicting_or_missing_stop_identity_leaves_other_transcripts_alone() -> TestResult {
    let store = Store::new()?;
    store.explorer()?;
    let workflow = store.workflow_agent()?;
    let gateway = Gateway::default();
    let hook = store.hook(&gateway)?;
    let conflict = format!(
        r#","agent_id":"{EXPLORER}","agent_transcript_path":{}"#,
        serde_json::to_string(&workflow.to_string_lossy())?
    );
    for extra in ["", &conflict, r#","agent_id":"missing""#] {
        let payload = store.stdin("SubagentStop", extra);
        assert_eq!(hook.run(&payload, now()?, "invented").await.stderr, "");
    }
    assert_eq!(gateway.keys(), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn a_stop_catches_up_subagents_it_has_not_captured_and_then_leaves_them() -> TestResult {
    let store = Store::new()?;
    let explorer = store.explorer()?;
    store.workflow_agent()?;
    let gateway = Gateway::default();
    let hook = store.hook(&gateway)?;
    let stop = store.stdin("Stop", "");
    hook.run(&stop, now()?, "1791656243919-30e4c5d70").await;
    let mut keys = gateway.keys();
    keys.sort();
    assert_eq!(
        keys,
        [
            format!("claude-code:{PARENT}"),
            format!("claude-code:{EXPLORER}"),
            format!("claude-code:{WORKFLOW}"),
        ]
    );
    gateway.take();

    hook.run(&stop, now()?, "1791656243919-30e4c5d71").await;
    assert_eq!(gateway.keys(), [format!("claude-code:{PARENT}")]);
    gateway.take();

    let mut grown = std::fs::read_to_string(&explorer)?;
    grown.push_str(&line(
        "assistant",
        "c3",
        "and one more thing",
        Some(EXPLORER),
    ));
    grown.push('\n');
    std::fs::write(&explorer, grown)?;
    hook.run(&stop, now()?, "1791656243919-30e4c5d72").await;
    let mut keys = gateway.keys();
    keys.sort();
    assert_eq!(
        keys,
        [
            format!("claude-code:{PARENT}"),
            format!("claude-code:{EXPLORER}"),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn backfill_captures_parents_and_subagents_and_a_second_run_adds_nothing() -> TestResult {
    let store = Store::new()?;
    store.explorer()?;
    store.workflow_agent()?;
    let gateway = Gateway::default();
    let backfill = capture::backfill::Backfill::new(
        writer(store.home.path(), &gateway),
        capture::listing::store_roots(&environment(store.home.path())),
    );
    let ids = [HarnessId::ClaudeCode];

    let first = backfill.run(&ids, false, now()?).await;
    let totals = first.first().ok_or("no totals")?;
    assert_eq!(
        (
            totals.sessions,
            totals.messages,
            totals.added,
            totals.failures.len()
        ),
        (3, 6, 6, 0)
    );
    let batches = gateway.take();
    for key in [PARENT, EXPLORER, WORKFLOW] {
        the(&batches, &format!("claude-code:{key}"))?;
    }
    let workflow = the(&batches, &format!("claude-code:{WORKFLOW}"))?;
    assert_eq!(setting(workflow, "parent_session_id"), Some(PARENT));
    assert_eq!(workflow.finalize, None);

    let second = backfill.run(&ids, false, now()?).await;
    let totals = second.first().ok_or("no totals")?;
    assert_eq!(
        (
            totals.sessions,
            totals.messages,
            totals.added,
            totals.failures.len()
        ),
        (3, 6, 0, 0)
    );
    Ok(())
}

#[tokio::test]
async fn backfill_writes_the_event_ids_the_hook_wrote() -> TestResult {
    let store = Store::new()?;
    store.explorer()?;
    let gateway = Gateway::default();
    store
        .hook(&gateway)?
        .run(&store.stdin("Stop", ""), now()?, "1791656243919-30e4c5d70")
        .await;
    let backfill = capture::backfill::Backfill::new(
        writer(store.home.path(), &gateway),
        capture::listing::store_roots(&environment(store.home.path())),
    );
    let found = backfill.run(&[HarnessId::ClaudeCode], false, now()?).await;
    let totals = found.first().ok_or("no totals")?;
    assert_eq!((totals.sessions, totals.added), (2, 0));
    Ok(())
}

#[derive(Clone, Default)]
struct Down;

#[async_trait]
impl capture::writer::CaptureTransport for Down {
    async fn post(&self, _body: String) -> Result<CaptureResult, capture::writer::PostError> {
        Err(capture::writer::PostError::Network {
            message: "connection refused".to_owned(),
        })
    }
}

fn spooled_keys(home: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut keys = Vec::new();
    for entry in std::fs::read_dir(home.join("spool"))? {
        let path = entry?.path();
        if path.is_file() {
            let batch: CaptureBatchRequest = serde_json::from_slice(&std::fs::read(&path)?)?;
            keys.push(batch.session_key);
        }
    }
    keys.sort();
    Ok(keys)
}

#[tokio::test]
async fn a_subagent_stop_during_an_outage_spools_only_the_subagent() -> TestResult {
    let store = Store::new()?;
    store.explorer()?;
    let env = environment(store.home.path());
    let hook = capture::hook::ClaudeHook::new(
        capture::writer::CaptureWriter::new(
            Down,
            capture::spool::CaptureSpool::new(store.home.path().join("spool")),
            None,
            None,
        ),
        &config::Paths::new(&env)?,
    );
    hook.run(
        &store.stdin("SubagentStop", &format!(r#","agent_id":"{EXPLORER}""#)),
        now()?,
        "1791656243919-30e4c5d71",
    )
    .await;
    assert_eq!(
        spooled_keys(store.home.path())?,
        vec![format!("claude-code:{EXPLORER}")]
    );
    Ok(())
}

fn down_hook(
    store: &Store,
    spool: PathBuf,
) -> Result<capture::hook::ClaudeHook<Down>, config::ConfigError> {
    let env = environment(store.home.path());
    Ok(capture::hook::ClaudeHook::new(
        capture::writer::CaptureWriter::new(
            Down,
            capture::spool::CaptureSpool::new(spool),
            None,
            None,
        ),
        &config::Paths::new(&env)?,
    ))
}

#[tokio::test]
async fn repeated_stops_during_an_outage_spool_a_subagent_once() -> TestResult {
    let store = Store::new()?;
    store.explorer()?;
    let hook = down_hook(&store, store.home.path().join("spool"))?;
    for key in ["1791656243919-30e4c5d71", "1791656243920-30e4c5d72"] {
        let run = hook.run(&store.stdin("Stop", ""), now()?, key).await;
        assert_eq!(run.exit, 0);
    }
    let keys = spooled_keys(store.home.path())?;
    let parent = format!("claude-code:{PARENT}");
    let subagent = format!("claude-code:{EXPLORER}");
    assert_eq!(keys, vec![parent.clone(), parent, subagent]);
    Ok(())
}

#[tokio::test]
async fn a_stop_that_cannot_save_the_parent_or_a_subagent_exits_1() -> TestResult {
    let store = Store::new()?;
    store.explorer()?;
    let blocked = store.home.path().join("spool");
    std::fs::write(&blocked, "not a directory")?;
    let hook = down_hook(&store, blocked)?;
    let run = hook
        .run(&store.stdin("Stop", ""), now()?, "1791656243919-30e4c5d71")
        .await;
    assert_eq!(run.exit, 1, "{}", run.stderr);
    assert_eq!(run.stderr.matches("capture batch was NOT saved").count(), 2);
    Ok(())
}

#[tokio::test]
async fn backfill_reads_every_codex_session() -> TestResult {
    let home = tempfile::tempdir()?;
    let day = home.path().join(".codex/sessions/2026/10/30");
    std::fs::create_dir_all(&day)?;
    for id in [
        "01a18e31-2073-7cc2-be8a-8e36c42f8948",
        "01a18e31-2073-7cc2-be8a-8e36c42f8949",
    ] {
        std::fs::write(
            day.join(format!("rollout-2026-10-30T15-00-00-{id}.jsonl")),
            format!(
                r#"{{"timestamp":"2026-10-30T15:00:00.000Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/work/codex"}}}}
{{"timestamp":"2026-10-30T15:00:03.000Z","type":"response_item","payload":{{"type":"message","role":"user","id":"msg_user","content":[{{"type":"input_text","text":"apply the patch"}}]}}}}
{{"timestamp":"2026-10-30T15:00:10.000Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"Applied."}}]}}}}
"#
            ),
        )?;
    }
    let gateway = Gateway::default();
    let totals = capture::backfill::Backfill::new(
        writer(home.path(), &gateway),
        capture::listing::store_roots(&environment(home.path())),
    )
    .run(&[HarnessId::Codex], false, now()?)
    .await;
    let codex = totals.first().ok_or("no totals")?;
    assert_eq!((codex.sessions, codex.failures.len()), (2, 0));
    assert!(codex.added > 0, "backfill added no codex messages");
    Ok(())
}

#[tokio::test]
async fn backfill_reads_every_dsh_session_and_a_second_run_adds_nothing() -> TestResult {
    let home = tempfile::tempdir()?;
    let sessions = [
        (
            "--work-dsh--",
            "session-09517129-cb94-487b-a8da-10a015a7d984",
        ),
        ("--home-dana--", "1cf1bf29-57f2-483d-8d72-1980e4e52d20"),
    ];
    for (workspace, id) in sessions {
        let folder = home.path().join(".dsh/sessions").join(workspace).join(id);
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join("session.lock"), "")?;
        let log = format!(
            r#"{{"type":"session","version":4,"id":"{id}","cwd":"/work/dsh"}}
{{"type":"user/message","seq":1,"time":1793018984235,"data":{{"content":[{{"type":"text","text":"list the files"}}],"source":{{"kind":"user"}},"role":"user","id":"u-1"}}}}
{{"type":"assistant/message","seq":2,"data":{{"turn":1,"message":{{"role":"assistant","content":[{{"type":"text","text":"Listing."}}],"id":"a-1"}}}}}}
{{"type":"turn/end","seq":3,"data":{{"turn":1,"reason":{{"kind":"completed"}}}}}}
"#
        );
        std::fs::write(
            folder.join("session.v4.jsonl.zstd"),
            zstd::encode_all(log.as_bytes(), 0)?,
        )?;
    }
    let gateway = Gateway::default();
    let backfill = capture::backfill::Backfill::new(
        writer(home.path(), &gateway),
        capture::listing::store_roots(&environment(home.path())),
    );
    let first = backfill.run(&[HarnessId::Dsh], false, now()?).await;
    let dsh = first.first().ok_or("no dsh totals")?;
    assert_eq!((dsh.sessions, dsh.failures.len()), (2, 0));
    assert!(dsh.added > 0, "backfill added no dsh messages");
    let mut keys = gateway.keys();
    keys.sort();
    let mut expected = sessions.map(|(_, id)| format!("dsh:{id}")).to_vec();
    expected.sort();
    assert_eq!(keys, expected);
    let second = backfill.run(&[HarnessId::Dsh], false, now()?).await;
    let dsh = second.first().ok_or("no dsh totals")?;
    assert_eq!((dsh.sessions, dsh.added, dsh.failures.len()), (2, 0, 0));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_dsh_session_fails_alone_and_the_rest_are_captured() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir()?;
    let workspace = home.path().join(".dsh/sessions/--work-dsh--");
    let healthy = "1cf1bf29-57f2-483d-8d72-1980e4e52d20";
    let locked = "2cf1bf29-57f2-483d-8d72-1980e4e52d21";
    for id in [healthy, locked] {
        let folder = workspace.join(id);
        std::fs::create_dir_all(&folder)?;
        let log = format!(
            r#"{{"type":"session","version":4,"id":"{id}","cwd":"/work/dsh"}}
{{"type":"user/message","seq":1,"time":1793018984235,"data":{{"content":[{{"type":"text","text":"list the files"}}],"source":{{"kind":"user"}},"role":"user","id":"u-1"}}}}
{{"type":"turn/end","seq":2,"data":{{"turn":1,"reason":{{"kind":"completed"}}}}}}
"#
        );
        std::fs::write(
            folder.join("session.v4.jsonl.zstd"),
            zstd::encode_all(log.as_bytes(), 0)?,
        )?;
    }
    let locked_folder = workspace.join(locked);
    std::fs::set_permissions(&locked_folder, std::fs::Permissions::from_mode(0o000))?;
    if std::fs::read_dir(&locked_folder).is_ok() {
        std::fs::set_permissions(&locked_folder, std::fs::Permissions::from_mode(0o755))?;
        return Ok(());
    }
    let gateway = Gateway::default();
    let totals = capture::backfill::Backfill::new(
        writer(home.path(), &gateway),
        capture::listing::store_roots(&environment(home.path())),
    )
    .run(&[HarnessId::Dsh], false, now()?)
    .await;
    std::fs::set_permissions(&locked_folder, std::fs::Permissions::from_mode(0o755))?;
    let dsh = totals.first().ok_or("no dsh totals")?;
    assert_eq!((dsh.sessions, dsh.failures.len()), (2, 1));
    assert_eq!(gateway.keys(), vec![format!("dsh:{healthy}")]);
    Ok(())
}

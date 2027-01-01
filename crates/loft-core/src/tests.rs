use super::*;
use loft_harness::fake::FakeHarness;
use loft_protocol::{
    DecisionKind, ItemBody, PermissionMode, RequestStatus, Snapshot, ThreadWorkspace,
};
use std::time::Duration;

struct Fixture {
    core: Arc<Core>,
    _dir: tempfile::TempDir,
    db: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let core = Core::new(
        Store::open(&db).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            secrets_dir: dir.path().join("secrets"),
            ..Default::default()
        },
    );
    Fixture {
        core,
        _dir: dir,
        db,
    }
}

async fn new_thread(core: &Arc<Core>, dir: &std::path::Path) -> Thread {
    let Response::Project { project } = core
        .handle(Request::AddProject {
            path: dir.to_string_lossy().into_owned(),
            name: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Response::Thread { thread } = core
        .handle(Request::CreateThread {
            project_id: project.id,
            harness: HarnessId(HarnessId::FAKE.into()),
            title: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    thread
}

fn thread_snapshot(
    core: &Core,
    id: &ThreadId,
) -> (
    Thread,
    Vec<loft_protocol::Turn>,
    Vec<Item>,
    Vec<loft_protocol::RuntimeRequest>,
) {
    match core.snapshot(&Topic::Thread(id.clone())).unwrap() {
        Snapshot::Thread {
            thread,
            turns,
            items,
            requests,
            ..
        } => (thread, turns, items, requests),
        _ => panic!(),
    }
}

async fn wait_for(
    core: &Core,
    id: &ThreadId,
    pred: impl Fn(&Thread, &[loft_protocol::Turn]) -> bool,
) {
    for _ in 0..300 {
        let (thread, turns, _, _) = thread_snapshot(core, id);
        if pred(&thread, &turns) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not reached");
}

fn turn_done(_: &Thread, turns: &[loft_protocol::Turn]) -> bool {
    turns.last().is_some_and(|t| t.status.is_terminal())
}

/// A worktree being made or removed for another thread (a cleanup removing
/// gigabytes of build output took half a minute) never holds up a message
/// to a thread that has no worktree to set up.
#[tokio::test]
async fn a_message_never_waits_on_another_threads_worktree() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let held = f.core.worktree_lock.lock().await;
    tokio::time::timeout(
        Duration::from_secs(5),
        f.core.handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "hello".into(),
            attachments: vec![],
        }),
    )
    .await
    .expect("the message waited for another thread's worktree")
    .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    drop(held);
}

#[tokio::test]
async fn message_streams_and_completes() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let mut bus = f.core.subscribe();

    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "hello world".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;

    let (thread_now, turns, items, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(thread_now.title, "hello world");
    assert_eq!(thread_now.status, ThreadStatus::Idle);
    assert!(thread_now.native_session_id.is_some());
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert!(matches!(&items[0].body, ItemBody::UserMessage { text, .. } if text == "hello world"));
    assert!(
        matches!(&items[1].body, ItemBody::AssistantMessage { text } if text == "echo: hello world"),
        "{:?}",
        items[1]
    );
    assert_eq!(items[1].status, ItemStatus::Completed);

    // Deltas were broadcast with contiguous offsets.
    let mut rebuilt = String::new();
    while let Ok(msg) = bus.try_recv() {
        if let BusMsg::Delta(d) = msg {
            assert_eq!(d.offset, rebuilt.len());
            rebuilt.push_str(&d.text);
        }
    }
    assert_eq!(rebuilt, "echo: hello world");
}

#[tokio::test]
async fn drafts_persist_until_the_first_message() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    assert!(!thread.is_started());
    f.core
        .handle(Request::SetDraft {
            thread_id: thread.id.clone(),
            text: "half a thought".into(),
        })
        .await
        .unwrap();
    let (t, _, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(t.draft_text(), Some("half a thought"));
    assert_eq!(
        t.updated_at_ms, thread.updated_at_ms,
        "drafts don't re-sort"
    );

    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "half a thought, finished".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (t, _, _, _) = thread_snapshot(&f.core, &thread.id);
    assert!(t.is_started());
    assert_eq!(t.draft, None, "sending clears the draft");
}

#[tokio::test]
async fn delete_thread_erases_it() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "hello".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    f.core
        .handle(Request::DeleteThread {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap();
    let threads = f.core.with_store(|s| s.threads()).unwrap();
    assert!(threads.iter().all(|t| t.id != thread.id));
    let (turns, items) = f
        .core
        .with_store(|s| Ok((s.turns(&thread.id)?, s.items(&thread.id)?)))
        .unwrap();
    assert!(turns.is_empty() && items.is_empty());
    // Gone for clients too.
    let err = f
        .core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "again".into(),
            attachments: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

/// What a tool answered with in pictures (an image read, a screenshot) is
/// kept with the thread's attachments and named on the call, and goes when
/// the thread does.
#[tokio::test]
async fn pictures_tools_answer_with_are_kept_with_the_thread() {
    let dir = tempfile::tempdir().unwrap();
    let attachments = dir.path().join("attachments");
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            attachments_dir: attachments.clone(),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, dir.path()).await;
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "see:2".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    let (_, _, items, _) = thread_snapshot(&core, &thread.id);
    let pictures: Vec<_> = items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::ToolCall { images, .. } => Some(images.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(pictures.len(), 2, "{items:?}");
    for images in &pictures {
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime, "image/png");
        let path = std::path::Path::new(&images[0].path);
        assert!(path.starts_with(attachments.join(thread.id.as_str())));
        assert!(std::fs::read(path).unwrap().starts_with(b"\x89PNG"));
    }
    // Saved with the call, as clients will load it again.
    let stored = core.with_store(|s| s.items(&thread.id)).unwrap();
    assert!(stored.iter().any(|i| matches!(&i.body,
        ItemBody::ToolCall { images, .. } if images == &pictures[0])));

    core.handle(Request::DeleteThread {
        thread_id: thread.id.clone(),
    })
    .await
    .unwrap();
    assert!(!attachments.join(thread.id.as_str()).exists());
}

#[tokio::test]
async fn second_turn_rejected_while_running_then_interrupt() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "slow one two three four five six".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    let err = f
        .core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "again".into(),
            attachments: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);

    // Mid-stream, the snapshot overlays live text. (How soon there is some
    // depends on how busy the computer is.)
    let streamed = || {
        let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
        matches!(
            items.get(1).map(|i| &i.body),
            Some(ItemBody::AssistantMessage { text }) if !text.is_empty()
        )
    };
    for _ in 0..500 {
        if streamed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(streamed());

    f.core
        .handle(Request::Interrupt {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (_, turns, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
}

#[tokio::test]
async fn steering_goes_into_the_running_turn() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    // Idle: a steer is just a message.
    f.core
        .handle(Request::Steer {
            thread_id: thread.id.clone(),
            text: "slow one two three four five six".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.core
        .handle(Request::Steer {
            thread_id: thread.id.clone(),
            text: "also this".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (_, turns, items, _) = thread_snapshot(&f.core, &thread.id);
    // One turn, not stopped: both messages in it, and the agent heard the second.
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Completed);
    let users: Vec<&str> = items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["slow one two three four five six", "also this"]);
    assert!(items.iter().any(|i| matches!(&i.body,
        ItemBody::AssistantMessage { text } if text == "heard: also this")));
    assert!(
        items
            .iter()
            .all(|i| i.turn_id.as_ref() == Some(&turns[0].id))
    );
}

#[tokio::test]
async fn approval_allow_flow() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "please approve this".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.status == ThreadStatus::WaitingApproval
    })
    .await;
    let (_, _, items, requests) = thread_snapshot(&f.core, &thread.id);
    let request = &requests[0];
    assert_eq!(request.status, RequestStatus::Open);
    assert!(request.item_id.is_some(), "request linked to its tool item");
    assert!(
        items
            .iter()
            .any(|i| Some(&i.id) == request.item_id.as_ref())
    );

    f.core
        .handle(Request::RespondRequest {
            thread_id: thread.id.clone(),
            request_id: request.id.clone(),
            decision: DecisionKind::AllowOnce,
            reply: None,
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (thread_now, turns, items, requests) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert_eq!(thread_now.status, ThreadStatus::Idle);
    assert_eq!(requests[0].status, RequestStatus::Resolved);
    assert_eq!(requests[0].decision, Some(DecisionKind::AllowOnce));
    let tool = items
        .iter()
        .find(|i| matches!(i.body, ItemBody::ToolCall { .. }))
        .unwrap();
    assert_eq!(tool.status, ItemStatus::Completed);
}

#[tokio::test]
async fn question_answers_reach_the_agent_and_stay_on_record() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "a question for you".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.status == ThreadStatus::WaitingApproval
    })
    .await;
    let (_, _, _, requests) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(requests[0].kind, loft_protocol::RequestKind::Question);
    let questions = requests[0].questions();
    assert_eq!(questions.len(), 2);
    let reply = loft_protocol::RequestReply {
        answers: vec![loft_protocol::QuestionAnswer {
            id: questions[0].id.clone(),
            answers: vec!["SQLite".into()],
        }],
        message: None,
    };
    f.core
        .handle(Request::RespondRequest {
            thread_id: thread.id.clone(),
            request_id: requests[0].id.clone(),
            decision: DecisionKind::AllowOnce,
            reply: Some(reply.clone()),
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (_, _, items, requests) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(requests[0].reply.as_ref(), Some(&reply));
    assert!(items.iter().any(|i| matches!(&i.body,
        ItemBody::AssistantMessage { text } if text.contains("SQLite"))));
}

#[tokio::test]
async fn async_question_stays_open_after_turn_and_answers_start_next_turn() {
    use loft_harness::{
        Capabilities, Harness, HarnessEvent, SessionCommand, SessionConfig, SessionHandle,
    };

    struct AsyncQuestionHarness;
    impl Harness for AsyncQuestionHarness {
        fn id(&self) -> HarnessId {
            HarnessId("async-q".into())
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                steer: true,
                ..Default::default()
            }
        }
        fn open_session(&self, _cfg: SessionConfig) -> anyhow::Result<SessionHandle> {
            let (handle, mut ends) = SessionHandle::pair();
            tokio::spawn(async move {
                let mut counter = 0u32;
                while let Some(cmd) = ends.commands.recv().await {
                    match cmd {
                        SessionCommand::StartTurn(input) => {
                            counter += 1;
                            let _ = ends.events.send(HarnessEvent::TurnStarted);
                            let item_id = format!("q-item-{counter}");
                            let req_id = format!("async-q:{item_id}");
                            if input.text.contains("ask") {
                                let questions = vec![loft_protocol::Question {
                                    id: "q0".into(),
                                    header: String::new(),
                                    question: "Favorite color?".into(),
                                    options: vec![
                                        loft_protocol::QuestionOption {
                                            label: "Red".into(),
                                            description: String::new(),
                                        },
                                        loft_protocol::QuestionOption {
                                            label: "Blue".into(),
                                            description: String::new(),
                                        },
                                    ],
                                    multi_select: false,
                                    allow_other: true,
                                    secret: false,
                                }];
                                let _ = ends.events.send(HarnessEvent::ItemStarted {
                                    native_id: item_id.clone(),
                                    body: ItemBody::ToolCall {
                                        tool: "AskUserQuestion".into(),
                                        tool_kind: loft_protocol::ToolKind::Other,
                                        title: "Favorite color?".into(),
                                        input: serde_json::json!({ "questions": questions }),
                                        output: None,
                                        is_error: false,
                                        images: vec![],
                                    },
                                    parent: None,
                                });
                                let _ = ends.events.send(HarnessEvent::RequestOpened {
                                    native_id: req_id,
                                    kind: loft_protocol::RequestKind::Question,
                                    title: "Question: Favorite color?".into(),
                                    detail: serde_json::json!({ "questions": questions, "async": true }),
                                    options: vec![DecisionKind::AllowOnce, DecisionKind::Deny],
                                    related_item: Some(item_id.clone()),
                                });
                                let _ = ends.events.send(HarnessEvent::ItemCompleted {
                                    native_id: item_id,
                                    body: None,
                                    tool_result: None,
                                    status: ItemStatus::Completed,
                                });
                            } else {
                                let msg_id = format!("m-{counter}");
                                let _ = ends.events.send(HarnessEvent::ItemStarted {
                                    native_id: msg_id.clone(),
                                    body: ItemBody::AssistantMessage {
                                        text: format!("Echo: {}", input.text),
                                    },
                                    parent: None,
                                });
                                let _ = ends.events.send(HarnessEvent::ItemCompleted {
                                    native_id: msg_id,
                                    body: None,
                                    tool_result: None,
                                    status: ItemStatus::Completed,
                                });
                            }
                            let _ = ends.events.send(HarnessEvent::TurnCompleted {
                                status: TurnStatus::Completed,
                                usage: None,
                                error: None,
                            });
                        }
                        SessionCommand::Respond {
                            native_request_id,
                            decision,
                            reply,
                        } => {
                            let _ = ends.events.send(HarnessEvent::RequestResolved {
                                native_id: native_request_id,
                            });
                            if decision == DecisionKind::AllowOnce
                                && let Some(reply) = reply
                            {
                                let answer = reply.format_answers(&[loft_protocol::Question {
                                    id: "q0".into(),
                                    question: "Favorite color?".into(),
                                    ..Default::default()
                                }]);
                                let _ = ends.events.send(HarnessEvent::TurnStarted);
                                let _ = ends.events.send(HarnessEvent::ItemStarted {
                                    native_id: "ans-reply".into(),
                                    body: ItemBody::AssistantMessage {
                                        text: format!("Picked: {answer}"),
                                    },
                                    parent: None,
                                });
                                let _ = ends.events.send(HarnessEvent::ItemCompleted {
                                    native_id: "ans-reply".into(),
                                    body: None,
                                    tool_result: None,
                                    status: ItemStatus::Completed,
                                });
                                let _ = ends.events.send(HarnessEvent::TurnCompleted {
                                    status: TurnStatus::Completed,
                                    usage: None,
                                    error: None,
                                });
                            }
                        }
                        SessionCommand::Shutdown => break,
                        _ => {}
                    }
                }
            });
            Ok(handle)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let core = Core::new(
        Store::open(&db).unwrap(),
        vec![Arc::new(AsyncQuestionHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            secrets_dir: dir.path().join("secrets"),
            ..Default::default()
        },
    );
    let Response::Project { project } = core
        .handle(Request::AddProject {
            path: dir.path().to_string_lossy().into_owned(),
            name: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Response::Thread { thread } = core
        .handle(Request::CreateThread {
            project_id: project.id,
            harness: HarnessId("async-q".into()),
            title: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };

    // 1. Agent asks an async question and immediately completes the turn.
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "please ask".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    let (thread_now, turns, _, requests) = thread_snapshot(&core, &thread.id);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert_eq!(thread_now.status, ThreadStatus::WaitingApproval);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].status, RequestStatus::Open);

    // 2. Answering the card after turn/completed starts the next turn and delivers it.
    let reply = loft_protocol::RequestReply {
        answers: vec![loft_protocol::QuestionAnswer {
            id: "q0".into(),
            answers: vec!["Blue".into()],
        }],
        message: None,
    };
    core.handle(Request::RespondRequest {
        thread_id: thread.id.clone(),
        request_id: requests[0].id.clone(),
        decision: DecisionKind::AllowOnce,
        reply: Some(reply),
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 2
            && turns[1].status == TurnStatus::Completed
            && t.status == ThreadStatus::Idle
    })
    .await;
    let (_, _, items, requests) = thread_snapshot(&core, &thread.id);
    assert_eq!(requests[0].status, RequestStatus::Resolved);
    assert!(items.iter().any(|i| matches!(&i.body,
        ItemBody::AssistantMessage { text } if text.contains("Favorite color?: Blue"))));

    // 3. Another async question dismissed when the user types a message instead.
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "please ask again".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |_, turns| {
        turns.len() == 3 && turns[2].status == TurnStatus::Completed
    })
    .await;
    let (_, _, _, requests) = thread_snapshot(&core, &thread.id);
    assert_eq!(requests.last().unwrap().status, RequestStatus::Open);

    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "actually never mind".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 4
            && turns[3].status == TurnStatus::Completed
            && t.status == ThreadStatus::Idle
    })
    .await;
    let (_, _, _, requests) = thread_snapshot(&core, &thread.id);
    assert_eq!(requests.last().unwrap().status, RequestStatus::Expired);
}

#[tokio::test]
async fn approving_a_plan_leaves_read_only_mode() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SetPermissionMode {
            thread_id: thread.id.clone(),
            mode: Some(PermissionMode::ReadOnly),
        })
        .await
        .unwrap();
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "make a plan".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.status == ThreadStatus::WaitingApproval
    })
    .await;
    let (_, _, _, requests) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(requests[0].kind, loft_protocol::RequestKind::Plan);
    assert!(requests[0].plan().is_some_and(|p| p.contains("greet")));
    f.core
        .handle(Request::RespondRequest {
            thread_id: thread.id.clone(),
            request_id: requests[0].id.clone(),
            decision: DecisionKind::AllowSession,
            reply: None,
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (thread_now, _, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(
        thread_now.permission_mode,
        Some(PermissionMode::AcceptEdits)
    );
}

#[tokio::test]
async fn deny_and_stop_interrupts() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "approve please".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.status == ThreadStatus::WaitingApproval
    })
    .await;
    let (_, _, _, requests) = thread_snapshot(&f.core, &thread.id);
    f.core
        .handle(Request::RespondRequest {
            thread_id: thread.id.clone(),
            request_id: requests[0].id.clone(),
            decision: DecisionKind::DenyAndStop,
            reply: None,
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (_, turns, items, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    let tool = items
        .iter()
        .find(|i| matches!(i.body, ItemBody::ToolCall { .. }))
        .unwrap();
    assert_eq!(tool.status, ItemStatus::Declined);
}

#[tokio::test]
async fn failed_turn_records_error_item() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "please fail".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (_, turns, items, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns[0].status, TurnStatus::Failed);
    assert!(
        items
            .iter()
            .any(|i| matches!(i.body, ItemBody::Error { .. }))
    );
}

#[tokio::test]
async fn a_failed_turn_is_asked_again_as_a_new_turn() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "please fail".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let (_, turns, _, _) = thread_snapshot(&f.core, &thread.id);
    let failed = turns[0].id.clone();
    f.core
        .handle(Request::RetryTurn {
            thread_id: thread.id.clone(),
            turn_id: failed,
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |_, turns| {
        turns.len() == 2 && turns[1].status.is_terminal()
    })
    .await;
    let (_, turns, items, _) = thread_snapshot(&f.core, &thread.id);
    let asked: Vec<&str> = items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(asked, ["please fail", "please fail"]);
    assert!(items.iter().any(|i| {
        matches!(i.body, ItemBody::UserMessage { .. }) && i.turn_id.as_ref() == Some(&turns[1].id)
    }));

    // A turn that isn't there: nothing is sent.
    let err = f
        .core
        .handle(Request::RetryTurn {
            thread_id: thread.id.clone(),
            turn_id: loft_protocol::TurnId::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn recovery_after_crash_interrupts_running_turns() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "slow a b c d e f g h".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Simulate a crash: open a second core on the same database.
    let core2 = Core::new(
        Store::open(&f.db).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions::default(),
    );
    assert_eq!(core2.recover().unwrap(), 1);
    let (thread_now, turns, _, _) = thread_snapshot(&core2, &thread.id);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    assert_eq!(thread_now.status, ThreadStatus::Idle);

    // The next message resumes the same native session.
    let session_before = thread_now.native_session_id.clone();
    core2
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "after crash".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&core2, &thread.id, |_, turns| {
        turns.len() == 2 && turns[1].status.is_terminal()
    })
    .await;
    let (thread_after, _, _, _) = thread_snapshot(&core2, &thread.id);
    assert_eq!(thread_after.native_session_id, session_before);
}

#[tokio::test]
async fn unknown_harness_and_missing_thread_are_errors() {
    let f = fixture();
    let err = f
        .core
        .handle(Request::Interrupt {
            thread_id: ThreadId::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    let err = f
        .core
        .handle(Request::AddProject {
            path: "/definitely/not/here".into(),
            name: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test]
async fn worktree_thread_created_on_first_message_merged_and_archived() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let worktrees = dir.path().join("worktrees");
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            worktrees_dir: worktrees.clone(),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, &repo).await;
    assert_eq!(
        thread.workspace,
        ThreadWorkspace::Local,
        "mode `ask` starts local"
    );

    let Response::Thread { thread } = core
        .handle(Request::SetThreadWorkspace {
            thread_id: thread.id.clone(),
            worktree: true,
            base: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        thread.workspace,
        ThreadWorkspace::NewWorktree { base: None }
    );

    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Add a greet() function!".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    let (thread, turns, _, _) = thread_snapshot(&core, &thread.id);
    let ThreadWorkspace::Worktree { path, branch, base } = thread.workspace.clone() else {
        panic!("{:?}", thread.workspace)
    };
    assert_eq!(branch, "agentloft/add-a-greet-function");
    assert_eq!(base, "main");
    assert_eq!(thread.cwd, path);
    let wt = PathBuf::from(&path);
    assert!(wt.starts_with(worktrees.join("repo")), "{path}");
    assert_eq!(git(&wt, &["branch", "--show-current"]), branch);
    assert!(
        turns[0].checkpoint_before.is_some(),
        "checkpoints in the worktree"
    );

    // The workspace is fixed once the thread has started.
    assert!(
        core.handle(Request::SetThreadWorkspace {
            thread_id: thread.id.clone(),
            worktree: false,
            base: None,
        })
        .await
        .is_err()
    );

    // The agent's (uncommitted) edits merge back into main as one commit.
    std::fs::write(wt.join("greet.py"), "def greet(): ...\n").unwrap();
    let Response::Text { text } = core
        .handle(Request::MergeThread {
            thread_id: thread.id.clone(),
            message: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(text.starts_with("Merged 1 file into main"), "{text}");
    assert!(repo.join("greet.py").exists());
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%s"]),
        "Add a greet() function!"
    );

    // Archiving refuses a dirty worktree unless forced, then removes it.
    std::fs::write(wt.join("wip.txt"), "x").unwrap();
    let err = core
        .handle(Request::ArchiveThread {
            thread_id: thread.id.clone(),
            force: false,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let Response::Thread { thread } = core
        .handle(Request::ArchiveThread {
            thread_id: thread.id.clone(),
            force: true,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(thread.status, ThreadStatus::Archived);
    assert!(!wt.exists());
    assert_eq!(
        git(&repo, &["branch", "--list", &branch]).trim_start_matches("* "),
        branch,
        "branch kept"
    );

    // Unarchive re-creates the worktree from the kept branch.
    let Response::Thread { thread } = core
        .handle(Request::UnarchiveThread {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(thread.status, ThreadStatus::Idle);
    assert_eq!(git(&wt, &["branch", "--show-current"]), branch);
    assert!(wt.join("greet.py").exists(), "merged work is on the branch");

    // Renames go through the actor, so they stick.
    let Response::Thread { thread } = core
        .handle(Request::RenameThread {
            thread_id: thread.id.clone(),
            title: "  Greeting work ".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(thread.title, "Greeting work");
    let (thread, ..) = thread_snapshot(&core, &thread.id);
    assert_eq!(thread.title, "Greeting work");
}

#[tokio::test]
async fn merged_worktree_cleaned_up_then_made_again_in_the_same_folder() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.path().join("worktrees"),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, &repo).await;
    core.handle(Request::SetThreadWorkspace {
        thread_id: thread.id.clone(),
        worktree: true,
        base: None,
    })
    .await
    .unwrap();
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Add a greet() function".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    let (thread, ..) = thread_snapshot(&core, &thread.id);
    let session = thread.native_session_id.clone().expect("a session");
    let ThreadWorkspace::Worktree { path, branch, .. } = thread.workspace.clone() else {
        panic!("{:?}", thread.workspace)
    };
    let wt = PathBuf::from(&path);

    // Not in main yet: nothing to clean up.
    std::fs::write(wt.join("greet.py"), "def greet(): ...\n").unwrap();
    let err = core
        .handle(Request::CleanUpWorktree {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{}", err.message);
    assert!(wt.exists());

    // Merged: the thread says so, and cleaning up removes the worktree and
    // its branch.
    core.handle(Request::MergeThread {
        thread_id: thread.id.clone(),
        message: None,
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, _| t.landed).await;
    let Response::Thread { thread } = core
        .handle(Request::CleanUpWorktree {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let ThreadWorkspace::Released { tip: Some(tip), .. } = thread.workspace.clone() else {
        panic!("{:?}", thread.workspace)
    };
    assert!(!thread.landed);
    assert_eq!(thread.status, ThreadStatus::Idle, "the thread stays");
    assert!(!wt.exists());
    assert_eq!(git(&repo, &["branch", "--list", &branch]), "");

    // The deleted branch can come back where it was.
    let Response::Thread { thread } = core
        .handle(Request::RestoreBranch {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        thread.workspace,
        ThreadWorkspace::Released { tip: None, .. }
    ));
    assert_eq!(git(&repo, &["rev-parse", &branch]), tip);
    git(&repo, &["branch", "-D", &branch]);

    // The next message makes a new worktree in the same folder, from main
    // as it is now, and the agent carries on its session, told why.
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Now add a farewell() too".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |_, turns| {
        turns.len() == 2 && turns[1].status.is_terminal()
    })
    .await;
    let (thread, _, items, _) = thread_snapshot(&core, &thread.id);
    let ThreadWorkspace::Worktree {
        path: again,
        branch: branch_again,
        base,
    } = thread.workspace.clone()
    else {
        panic!("{:?}", thread.workspace)
    };
    assert_eq!(again, path, "same folder");
    assert_eq!(thread.cwd, path);
    assert_eq!(branch_again, branch, "the old name, free again");
    assert_eq!(base, "main");
    assert!(
        wt.join("greet.py").exists(),
        "starts from main, merged work in"
    );
    assert_eq!(thread.native_session_id.as_deref(), Some(session.as_str()));
    assert!(items.iter().any(|i| matches!(&i.body,
        ItemBody::Notice { text, .. } if text.starts_with(&format!("New worktree on {branch}")))));
    assert!(
        items.iter().any(|i| matches!(&i.body,
        ItemBody::AssistantMessage { text } if text.contains("worktree (branch"))),
        "the agent is told"
    );

    // Archiving a landed thread drops its branch too; unarchiving leaves
    // the worktree to the next message.
    std::fs::write(wt.join("farewell.py"), "def farewell(): ...\n").unwrap();
    core.handle(Request::MergeThread {
        thread_id: thread.id.clone(),
        message: None,
    })
    .await
    .unwrap();
    let Response::Thread { thread } = core
        .handle(Request::ArchiveThread {
            thread_id: thread.id.clone(),
            force: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(
        matches!(
            thread.workspace,
            ThreadWorkspace::Released { tip: Some(_), .. }
        ),
        "{:?}",
        thread.workspace
    );
    assert!(!wt.exists());
    assert_eq!(git(&repo, &["branch", "--list", &branch]), "");
    let Response::Thread { thread } = core
        .handle(Request::UnarchiveThread {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(thread.status, ThreadStatus::Idle);
    assert!(matches!(thread.workspace, ThreadWorkspace::Released { .. }));
    assert!(!wt.exists());

    // Leftovers: a branch with nothing of its own goes, one with work not
    // in main stays.
    git(&repo, &["branch", "agentloft/old", "main"]);
    git(&repo, &["switch", "-q", "-c", "agentloft/wip"]);
    std::fs::write(repo.join("wip.txt"), "wip\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "wip"]);
    git(&repo, &["switch", "-q", "main"]);
    let Response::WorktreeLeftovers { leftovers } =
        core.handle(Request::WorktreeLeftovers).await.unwrap()
    else {
        panic!()
    };
    let find = |name: &str| {
        leftovers
            .iter()
            .find(|l| l.branch.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("{name} in {leftovers:?}"))
            .clone()
    };
    assert!(find("agentloft/old").landed);
    let wip = find("agentloft/wip");
    assert!(!wip.landed);
    assert_eq!(wip.ahead, 1);
    let Response::Text { text } = core
        .handle(Request::RemoveWorktreeLeftovers { leftovers })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(text.starts_with("Removed 1 branch"), "{text}");
    assert_eq!(git(&repo, &["branch", "--list", "agentloft/old"]), "");
    assert_ne!(git(&repo, &["branch", "--list", "agentloft/wip"]), "");
}

#[tokio::test]
async fn automatic_cleanup_never_deletes_a_remote_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, remote) = (dir.path().join("repo"), dir.path().join("remote.git"));
    std::fs::create_dir_all(&repo).unwrap();
    git(dir.path(), &["init", "-q", "--bare", "remote.git"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    let mut config = loft_config::Config::default();
    config.worktrees.cleanup = "auto".into();
    config.worktrees.delete_remote_branch = true;
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.path().join("worktrees"),
            config,
            ..Default::default()
        },
    );
    let thread = new_thread(&core, &repo).await;
    core.handle(Request::SetThreadWorkspace {
        thread_id: thread.id.clone(),
        worktree: true,
        base: None,
    })
    .await
    .unwrap();
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Add notes".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    let (thread, ..) = thread_snapshot(&core, &thread.id);
    let ThreadWorkspace::Worktree { path, branch, .. } = thread.workspace.clone() else {
        panic!("{:?}", thread.workspace)
    };
    let wt = PathBuf::from(&path);
    // Pushed, its pull request merged on GitHub (here: main took it).
    std::fs::write(wt.join("notes.txt"), "notes\n").unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["commit", "-qm", "notes"]);
    git(&wt, &["push", "-q", "origin", &branch]);
    git(&repo, &["merge", "-q", "--squash", &branch]);
    git(&repo, &["commit", "-qm", "Add notes (#1)"]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let head = git(&wt, &["rev-parse", "HEAD"]);
    core.thread_call(&thread.id, |reply| {
        crate::thread::ThreadCmd::SetPullRequest {
            pull_request: loft_protocol::PullRequest {
                number: 1,
                url: "https://github.com/a/b/pull/1".into(),
                title: "Add notes".into(),
                state: loft_protocol::PullRequestState::Merged,
                checks: Default::default(),
                review: None,
                head: Some(head),
                refreshed_at_ms: 0,
            },
            reply,
        }
    })
    .await
    .unwrap();

    // Cleaned up by itself: the worktree and local branch go, the remote
    // branch stays.
    core.check_landed(&thread.id, true).await;
    let (thread, ..) = thread_snapshot(&core, &thread.id);
    assert!(
        matches!(thread.workspace, ThreadWorkspace::Released { .. }),
        "{:?}",
        thread.workspace
    );
    assert!(!wt.exists());
    assert_eq!(git(&repo, &["branch", "--list", &branch]), "");
    assert_ne!(
        git(&remote, &["branch", "--list", &branch]),
        "",
        "the remote branch is kept"
    );
}

/// A repository with one commit, and a core that cleans up by itself.
fn auto_cleanup_fixture(dir: &std::path::Path) -> (PathBuf, Arc<Core>) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\ndata/\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let mut config = loft_config::Config::default();
    config.worktrees.cleanup = "auto".into();
    let core = Core::new(
        Store::open(&dir.join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.join("worktrees"),
            config,
            ..Default::default()
        },
    );
    (repo, core)
}

/// Send a message and wait for its turn to end.
async fn say(core: &Arc<Core>, id: &ThreadId, text: &str) {
    let before = thread_snapshot(core, id).1.len();
    core.handle(Request::SendMessage {
        thread_id: id.clone(),
        text: text.into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(core, id, |_, turns| {
        turns.len() > before && turns.iter().all(|t| t.status.is_terminal())
    })
    .await;
}

/// A thread with a worktree of its own, after its first message.
async fn worktree_thread(core: &Arc<Core>, repo: &std::path::Path) -> (Thread, PathBuf, String) {
    let thread = new_thread(core, repo).await;
    core.handle(Request::SetThreadWorkspace {
        thread_id: thread.id.clone(),
        worktree: true,
        base: None,
    })
    .await
    .unwrap();
    say(core, &thread.id, "Add notes").await;
    let thread = thread_snapshot(core, &thread.id).0;
    let ThreadWorkspace::Worktree { path, branch, .. } = thread.workspace.clone() else {
        panic!("{:?}", thread.workspace)
    };
    (thread, PathBuf::from(path), branch)
}

#[tokio::test]
async fn a_shared_worktree_is_cleaned_up_for_all_and_shared_again() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, core) = auto_cleanup_fixture(dir.path());
    let (first, wt, branch) = worktree_thread(&core, &repo).await;
    // Another thread in the same folder, as one an agent starts is.
    let mut second = first.clone();
    second.id = ThreadId::new();
    second.native_session_id = None;
    second.harness_sessions.clear();
    second.parent = Some(loft_protocol::ThreadParent {
        thread_id: first.id.clone(),
        turn_id: None,
        kind: loft_protocol::ForkKind::Spawned,
        detached: false,
    });
    core.commit(vec![Event::ThreadCreated {
        thread: second.clone(),
    }])
    .unwrap();
    std::fs::write(wt.join("notes.txt"), "notes\n").unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["commit", "-qm", "notes"]);
    git(&repo, &["merge", "-q", "--ff-only", &branch]);

    // Merged, but the other thread is at work there.
    core.handle(Request::SendMessage {
        thread_id: second.id.clone(),
        text: "slow".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    core.check_landed(&first.id, false).await;
    assert!(wt.exists());
    let err = core.clean_up_worktree(&first.id, true).await.unwrap_err();
    assert_eq!(err.message, "another thread works in this worktree");
    // Its turn over, the worktree goes, for both threads.
    wait_for(&core, &second.id, |t, turns| {
        turn_done(t, turns) && matches!(t.workspace, ThreadWorkspace::Released { .. })
    })
    .await;
    let (one, two) = (
        thread_snapshot(&core, &first.id).0,
        thread_snapshot(&core, &second.id).0,
    );
    assert!(matches!(
        &one.workspace,
        ThreadWorkspace::Released { tip: Some(_), .. }
    ));
    assert_eq!(one.workspace, two.workspace);
    assert!(!wt.exists());
    assert_eq!(git(&repo, &["branch", "--list", &branch]), "");

    // The first to go on makes it again, the other joins it there, so both
    // keep the folder their agent's conversation belongs to.
    say(&core, &second.id, "Go on").await;
    say(&core, &first.id, "Go on too").await;
    let (one, _, items, _) = thread_snapshot(&core, &first.id);
    let two = thread_snapshot(&core, &second.id).0;
    assert_eq!(one.workspace, two.workspace);
    assert_eq!(one.cwd, wt.to_string_lossy());
    assert!(wt.join("notes.txt").exists());
    assert!(items.iter().any(|i| matches!(&i.body,
        ItemBody::Notice { text, .. } if text.starts_with("Joined the worktree on"))));
}

#[tokio::test]
async fn a_worktree_nothing_was_done_in_goes_after_a_while() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, core) = auto_cleanup_fixture(dir.path());
    let (thread, wt, _) = worktree_thread(&core, &repo).await;
    let released = |core: &Core| {
        let thread = thread_snapshot(core, &thread.id).0;
        matches!(thread.workspace, ThreadWorkspace::Released { .. })
    };
    core.check_landed(&thread.id, false).await;
    assert!(!released(&core), "in use until just now");
    let mut old = thread_snapshot(&core, &thread.id).0;
    old.updated_at_ms -= 8 * 24 * 60 * 60 * 1000;
    core.save_thread(&old).unwrap();

    // Git calls it clean, but this may exist nowhere else.
    std::fs::create_dir_all(wt.join("data")).unwrap();
    std::fs::write(wt.join("data/local.db"), "rows").unwrap();
    core.check_landed(&thread.id, false).await;
    assert!(!released(&core), "it holds data");
    std::fs::remove_dir_all(wt.join("data")).unwrap();

    // Build output can be made again.
    std::fs::create_dir_all(wt.join("target/debug")).unwrap();
    std::fs::write(wt.join("target/CACHEDIR.TAG"), "Signature").unwrap();
    core.check_landed(&thread.id, false).await;
    assert!(released(&core));
    assert!(!wt.exists());
}

/// How many agent processes the fake was asked for, and each one's resume id.
struct Counted(FakeHarness, Arc<std::sync::Mutex<Vec<Option<String>>>>);

impl loft_harness::Harness for Counted {
    fn id(&self) -> loft_protocol::HarnessId {
        self.0.id()
    }
    fn capabilities(&self) -> loft_harness::Capabilities {
        self.0.capabilities()
    }
    fn open_session(
        &self,
        cfg: loft_harness::SessionConfig,
    ) -> anyhow::Result<loft_harness::SessionHandle> {
        self.1.lock().unwrap().push(cfg.resume.clone());
        self.0.open_session(cfg)
    }
}

#[tokio::test]
async fn an_idle_agent_is_closed_and_resumed_by_the_next_message() {
    let dir = tempfile::tempdir().unwrap();
    let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
    let idle = Duration::from_millis(150);
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(Counted(FakeHarness, opened.clone()))],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            close_idle_after: Some(idle),
            ..Default::default()
        },
    );
    let opened = || opened.lock().unwrap().clone();
    let thread = new_thread(&core, dir.path()).await;
    say(&core, &thread.id, "hello").await;
    say(&core, &thread.id, "at once").await;
    assert_eq!(opened(), [None], "one process while it is used");
    tokio::time::sleep(idle * 3).await;
    let (before, turns, ..) = thread_snapshot(&core, &thread.id);
    assert_eq!(before.status, ThreadStatus::Idle);
    assert_eq!(turns.len(), 2);
    say(&core, &thread.id, "after a while").await;
    let session = before.native_session_id.clone();
    assert!(session.is_some());
    assert_eq!(opened(), [None, session], "the same conversation");

    // One that has work in the background, or says it must stay, stays.
    for text in ["bgagents", "keepopen", "approve"] {
        let thread = new_thread(&core, dir.path()).await;
        let count = opened().len();
        core.handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: text.into(),
            attachments: vec![],
        })
        .await
        .unwrap();
        tokio::time::sleep(idle * 4).await;
        let (now, turns, _, requests) = thread_snapshot(&core, &thread.id);
        match text {
            "bgagents" => assert!(turn_done(&now, &turns) && now.is_waiting()),
            "keepopen" => assert!(turn_done(&now, &turns)),
            _ => assert_eq!(requests.len(), 1, "still asking"),
        }
        if text != "approve" {
            say(&core, &thread.id, "still there?").await;
        }
        assert_eq!(opened().len(), count + 1, "{text}");
    }
}

#[tokio::test]
async fn fork_gets_own_worktree_and_saved_context() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    // Git for Windows turns line endings into CRLF by default.
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.path().join("worktrees"),
            ..Default::default()
        },
    );
    let parent = new_thread(&core, &repo).await;
    core.handle(Request::SendMessage {
        thread_id: parent.id.clone(),
        text: "Make the greeting friendlier".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &parent.id, turn_done).await;
    // Uncommitted work in the parent's checkout at fork time.
    std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();

    let Response::Forked { thread, draft } = core
        .handle(Request::ForkThread {
            thread_id: parent.id.clone(),
            harness: None,
            share_workspace: false,

            at_turn: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let p = thread.parent.clone().expect("parent link");
    assert_eq!(p.thread_id, parent.id);
    assert_eq!(
        p.kind,
        loft_protocol::ForkKind::Handoff,
        "fake has no native fork"
    );
    assert!(draft.is_none(), "the composer is for the next message");
    assert!(thread.draft.is_none());
    assert!(
        thread.is_started(),
        "forks stay in the sidebar after restarting"
    );
    let (_, turns, items, _) = thread_snapshot(&core, &thread.id);
    assert!(turns.is_empty(), "forking doesn't start agent work");
    let [context] = items.as_slice() else {
        panic!("{items:?}")
    };
    let ItemBody::ContextSummary { text } = &context.body else {
        panic!("{context:?}")
    };
    assert!(context.turn_id.is_none());
    assert!(text.contains("- Make the greeting friendlier"), "{text}");
    assert!(text.contains(&format!("thread `{}`", parent.id)));
    let ThreadWorkspace::Worktree { path, branch, base } = &thread.workspace else {
        panic!("{:?}", thread.workspace)
    };
    assert_eq!(branch, "agentloft/make-the-greeting-friendlier-fork");
    assert_eq!(base, "main");
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(path).join("a.txt")).unwrap(),
        "one\ntwo\n",
        "fork starts from the parent's current state"
    );
    // The parent's checkout is untouched.
    assert_eq!(git(&repo, &["branch", "--show-current"]), "main");

    // Sharing the workspace instead keeps the parent's cwd.
    let Response::Forked { thread: shared, .. } = core
        .handle(Request::ForkThread {
            thread_id: parent.id.clone(),
            harness: None,
            share_workspace: true,

            at_turn: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(shared.cwd, parent.cwd);

    // Context belongs to the fork itself and survives closing the app
    // before sending anything. The harness gets it with the next message;
    // the transcript records only what the user actually typed.
    let child_id = thread.id.clone();
    core.shutdown().await;
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.path().join("worktrees"),
            ..Default::default()
        },
    );
    core.handle(Request::SendMessage {
        thread_id: child_id.clone(),
        text: "fail this attempt".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &child_id, turn_done).await;
    assert_eq!(
        thread_snapshot(&core, &child_id).1[0].status,
        TurnStatus::Failed
    );
    for (n, message) in ["Add a farewell too", "Use a warmer tone"]
        .iter()
        .enumerate()
    {
        core.handle(Request::SendMessage {
            thread_id: child_id.clone(),
            text: (*message).into(),
            attachments: vec![],
        })
        .await
        .unwrap();
        wait_for(&core, &child_id, |_, turns| {
            turns.len() == n + 2 && turns[n + 1].status.is_terminal()
        })
        .await;
        let (_, turns, items, _) = thread_snapshot(&core, &child_id);
        assert_eq!(turns[n + 1].status, TurnStatus::Completed);
        assert!(items.iter().any(|i| matches!(&i.body,
            ItemBody::UserMessage { text, .. } if text == message)));
        let reply = items
            .iter()
            .rev()
            .find_map(|i| match &i.body {
                ItemBody::AssistantMessage { text } => Some(text),
                _ => None,
            })
            .unwrap();
        if n == 0 {
            assert!(reply.contains("Make the greeting friendlier"), "{reply}");
            assert!(
                reply.contains("## Next message\nAdd a farewell too"),
                "{reply}"
            );
        } else {
            assert_eq!(
                reply,
                &format!("echo: {message}"),
                "context is included once"
            );
        }
    }
}

#[tokio::test]
async fn config_reload_applies_to_new_threads() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    let config = dir.path().join("config.toml");
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(config.clone()),
            ..Default::default()
        },
    );
    let t = new_thread(&core, &repo).await;
    assert_eq!(t.workspace, ThreadWorkspace::Local);

    std::fs::write(&config, "[worktrees]\nmode = \"worktree\"\n").unwrap();
    core.handle(Request::ReloadConfig).await.unwrap();
    let t = new_thread(&core, &repo).await;
    assert_eq!(t.workspace, ThreadWorkspace::NewWorktree { base: None });

    // A broken file is reported and the last good config stays.
    std::fs::write(&config, "[worktrees\n").unwrap();
    let err = core.handle(Request::ReloadConfig).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
    let t = new_thread(&core, &repo).await;
    assert_eq!(t.workspace, ThreadWorkspace::NewWorktree { base: None });
}

// Its `gh` is a shell script.
#[cfg(unix)]
#[tokio::test]
async fn pull_request_pushes_branch_and_calls_gh() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    // A stand-in `gh` that records its arguments and the PR body. Only
    // `pr create`: the thread's pull request is also asked about with
    // `pr view` (crate::pull_requests), here answered with "none".
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    let log = dir.path().join("gh.log");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\n[ \"$2\" = create ] || {{ echo 'no pull requests found' >&2; exit 1; }}\necho \"$@\" > '{log}'\ncat >> '{log}'\necho https://github.com/acme/repo/pull/7\n",
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut env: HashMap<String, String> = std::env::vars().collect();
    let path = format!(
        "{}:{}",
        bin.display(),
        env.get("PATH").cloned().unwrap_or_default()
    );
    env.insert("PATH".into(), path);
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            env: Arc::new(env),
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.path().join("worktrees"),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, &repo).await;
    core.handle(Request::SetThreadWorkspace {
        thread_id: thread.id.clone(),
        worktree: true,
        base: None,
    })
    .await
    .unwrap();
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Add a changelog".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    let (thread, ..) = thread_snapshot(&core, &thread.id);
    std::fs::write(PathBuf::from(&thread.cwd).join("CHANGELOG.md"), "# 1.0\n").unwrap();

    let Response::Text { text: url } = core
        .handle(Request::CreatePullRequest {
            thread_id: thread.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(url, "https://github.com/acme/repo/pull/7");
    let branch = thread.workspace.branch().unwrap().to_owned();
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%s", &branch]),
        "Add a changelog",
        "the agent's work was committed and pushed"
    );
    let gh_log = std::fs::read_to_string(&log).unwrap();
    assert!(
        gh_log.starts_with(&format!(
            "pr create --base main --head {branch} --title Add a changelog --body-file -"
        )),
        "{gh_log}"
    );
    assert!(gh_log.contains("## Requests") && gh_log.contains("- Add a changelog"));
}

#[tokio::test]
async fn revert_turn_restores_files_and_tells_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    // Git for Windows turns line endings into CRLF by default.
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            secrets_dir: dir.path().join("secrets"),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, &repo).await;
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "edit things".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    // What "the agent" did during the turn.
    std::fs::write(repo.join("a.txt"), "edited\n").unwrap();
    std::fs::write(repo.join("new.txt"), "new\n").unwrap();
    let (_, turns, ..) = thread_snapshot(&core, &thread.id);

    let Response::Text { text } = core
        .handle(Request::RevertTurn {
            thread_id: thread.id.clone(),
            turn_id: turns[0].id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(text, "Restored 2 files to how they were before turn 1.");
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one\n"
    );
    assert!(!repo.join("new.txt").exists());
    let (_, _, items, _) = thread_snapshot(&core, &thread.id);
    assert!(
        items
            .iter()
            .any(|i| matches!(&i.body, ItemBody::Notice { text: t, .. } if *t == text))
    );

    // The next prompt carries the note to the agent; the user's bubble doesn't.
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "continue".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |_, turns| {
        turns.len() == 2 && turns[1].status.is_terminal()
    })
    .await;
    let (_, _, items, _) = thread_snapshot(&core, &thread.id);
    let echoed: String = items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::AssistantMessage { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        echoed.contains("user reverted the workspace files"),
        "{echoed}"
    );
    assert!(
        items
            .iter()
            .any(|i| matches!(&i.body, ItemBody::UserMessage { text, .. } if text == "continue"))
    );
}

#[tokio::test]
async fn worktree_setup_runs_before_the_first_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let make_repo = |name: &str, setup: &str| {
        let repo = dir.path().join(name);
        std::fs::create_dir_all(repo.join(".agentloft")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@t"]);
        std::fs::write(
            repo.join(".agentloft/config.toml"),
            format!("[worktree]\nsetup = \"{setup}\"\ncopy = [\".env*\", \"secrets/*.json\"]\n"),
        )
        .unwrap();
        std::fs::write(repo.join(".gitignore"), ".env*\nsecrets/\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        std::fs::write(repo.join(".env"), "KEY=1\n").unwrap();
        std::fs::create_dir_all(repo.join("secrets")).unwrap();
        std::fs::write(repo.join("secrets/api.json"), "{}").unwrap();
        repo
    };
    let ok_repo = make_repo("ok", "echo ready > setup.txt");
    // The setup runs in `cmd` on Windows, where `;` separates nothing.
    let bad_repo = make_repo(
        "bad",
        if cfg!(windows) {
            "echo boom& exit 3"
        } else {
            "echo boom; exit 3"
        },
    );
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.path().join("worktrees"),
            ..Default::default()
        },
    );
    let mut results = Vec::new();
    for repo in [&ok_repo, &bad_repo] {
        let thread = new_thread(&core, repo).await;
        core.handle(Request::SetThreadWorkspace {
            thread_id: thread.id.clone(),
            worktree: true,
            base: None,
        })
        .await
        .unwrap();
        core.handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "go".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
        // The repository's own command: asked about first.
        answer_setup(&core, &thread.id, DecisionKind::AllowOnce).await;
        wait_for(&core, &thread.id, turn_done).await;
        results.push(thread_snapshot(&core, &thread.id));
    }

    let (thread, turns, items, _) = &results[0];
    let wt = PathBuf::from(&thread.cwd);
    assert_eq!(
        // `cmd` writes the space before `>` and a CRLF.
        std::fs::read_to_string(wt.join("setup.txt"))
            .unwrap()
            .trim_end(),
        "ready"
    );
    assert!(wt.join(".env").exists() && wt.join("secrets/api.json").exists());
    assert!(items.iter().any(|i| matches!(&i.body,
        ItemBody::Notice { text, .. } if text.starts_with("Worktree set up: `echo ready > setup.txt`"))));
    // The turn's checkpoint was taken after setup, so its diff excludes it.
    assert!(turns[0].checkpoint_before.is_some());

    let (_, _, items, _) = &results[1];
    assert!(items.iter().any(|i| matches!(&i.body,
        ItemBody::Notice { level: loft_protocol::NoticeLevel::Warning, text } if text.contains("boom"))));
    let echoed: String = items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::AssistantMessage { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(echoed.contains("setup command failed"), "{echoed}");
}

/// Wait for the worktree setup's request and answer it; returns the
/// command it asked about.
async fn answer_setup(core: &Arc<Core>, thread: &ThreadId, decision: DecisionKind) -> String {
    wait_for(core, thread, |t, _| {
        t.status == ThreadStatus::WaitingApproval
    })
    .await;
    let (_, _, _, requests) = thread_snapshot(core, thread);
    let request = requests
        .iter()
        .find(|r| r.status == RequestStatus::Open)
        .unwrap();
    assert!(request.title.starts_with("Worktree setup: "));
    core.handle(Request::RespondRequest {
        thread_id: thread.clone(),
        request_id: request.id.clone(),
        decision,
        reply: None,
    })
    .await
    .unwrap();
    request.detail["input"]["command"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A project's setup command comes from its own config (a cloned
/// repository's, or one an agent edited): it runs only once the person
/// allowed that very command, and is asked about again when it changes.
#[tokio::test]
async fn a_projects_setup_command_runs_only_once_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".agentloft")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    let set_setup = |cmd: &str| {
        std::fs::write(
            repo.join(".agentloft/config.toml"),
            format!("[worktree]\nsetup = \"{cmd}\"\n"),
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "setup"]);
    };
    set_setup("echo one > ran.txt");
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(home.join("config.toml")),
            flush_interval: Duration::from_millis(20),
            worktrees_dir: dir.path().join("worktrees"),
            ..Default::default()
        },
    );
    let start = || async {
        let thread = new_thread(&core, &repo).await;
        core.handle(Request::SetThreadWorkspace {
            thread_id: thread.id.clone(),
            worktree: true,
            base: None,
        })
        .await
        .unwrap();
        core.handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "go".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
        thread.id
    };
    let ran = |id: &ThreadId| {
        let (thread, _, _, _) = thread_snapshot(&core, id);
        PathBuf::from(thread.cwd).join("ran.txt").exists()
    };

    // Denied: the agent starts without it.
    let first = start().await;
    let asked = answer_setup(&core, &first, DecisionKind::Deny).await;
    assert_eq!(asked, "echo one > ran.txt");
    wait_for(&core, &first, turn_done).await;
    assert!(!ran(&first));
    let (_, turns, _, _) = thread_snapshot(&core, &first);
    assert_eq!(turns[0].status, TurnStatus::Completed);

    // Allowed: it runs, and runs again unasked.
    let second = start().await;
    answer_setup(&core, &second, DecisionKind::AllowOnce).await;
    wait_for(&core, &second, turn_done).await;
    assert!(ran(&second));
    let third = start().await;
    wait_for(&core, &third, turn_done).await;
    assert!(ran(&third));
    let (_, _, _, requests) = thread_snapshot(&core, &third);
    assert!(requests.is_empty(), "not asked again");

    // Another command: asked again; stopping ends the turn.
    set_setup("echo two > ran.txt");
    let fourth = start().await;
    assert_eq!(
        answer_setup(&core, &fourth, DecisionKind::DenyAndStop).await,
        "echo two > ran.txt"
    );
    wait_for(&core, &fourth, turn_done).await;
    assert!(!ran(&fourth));
    let (thread, turns, _, _) = thread_snapshot(&core, &fourth);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    assert_eq!(thread.status, ThreadStatus::Idle);
}

#[test]
fn ansi_codes_are_stripped() {
    assert_eq!(
        crate::strip_ansi("\u{1b}[1;32mname\u{1b}[0m = 1"),
        "name = 1"
    );
}

#[test]
fn agent_defaults_for_new_threads() {
    let mut config = loft_config::Config::default();
    config.harness.claude.default_model = "opus".into();
    config.harness.claude.default_effort = "high".into();
    config.harness.claude.default_permission_mode = "accept-edits".into();
    config
        .harness
        .claude
        .env
        .insert("ANTHROPIC_BASE_URL".into(), "http://proxy".into());
    let (model, mode, effort) = crate::thread_defaults(&config, &HarnessId::claude());
    assert_eq!(model.as_deref(), Some("opus"));
    assert_eq!(effort.as_deref(), Some("high"));
    assert_eq!(mode, Some(loft_protocol::PermissionMode::AcceptEdits));
    let (_, _, effort) = crate::thread_defaults(&config, &HarnessId(HarnessId::CODEX.into()));
    assert_eq!(effort, None, "auto");
    let base = std::collections::HashMap::from([("PATH".to_owned(), "/bin".to_owned())]);
    let env = crate::agent_env(&base, &config.harness.claude);
    assert_eq!(env["ANTHROPIC_BASE_URL"], "http://proxy");
    assert_eq!(env["PATH"], "/bin");
}

/// Agents' sessions name their thread and find `agent-device` first on
/// their PATH; the script it is runs `agentloftd device` on the home.
#[test]
fn agents_get_the_device_command_on_their_path() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = McpBridge {
        exe: dir.path().join("agentloftd"),
        home: dir.path().join("home with 'quotes'"),
    };
    let thread = ThreadId("t-1".into());
    let sep = loft_config::PATH_SEPARATOR;
    let base = std::collections::HashMap::from([("PATH".to_owned(), "/bin".to_owned())]);
    let hcfg = loft_config::HarnessConfig::default();
    let env = crate::session_env(&base, &hcfg, Some(&bridge), &thread);
    let bin = bridge.bin_dir().to_string_lossy().into_owned();
    assert_eq!(env["PATH"], format!("{bin}{sep}/bin"));
    assert_eq!(env[THREAD_ENV], "t-1");
    // Without the bridge there is no command, but the thread is still named.
    let env = crate::session_env(&base, &hcfg, None, &thread);
    assert_eq!(env["PATH"], "/bin");
    assert_eq!(env[THREAD_ENV], "t-1");

    bridge.install_cli().unwrap();
    let script = bridge.bin_dir().join("agent-device");
    let text = std::fs::read_to_string(&script).unwrap();
    assert!(text.contains(" device \"$@\""), "{text}");
    #[cfg(unix)]
    {
        // The script runs the daemon's binary with the home and its words.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(
            &bridge.exe,
            "#!/bin/sh\nfor a in \"$@\"; do echo \"[$a]\"; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&bridge.exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = std::process::Command::new(&script)
            .args(["tap", "ios:X", "1 2"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!(
                "[--home]\n[{}]\n[device]\n[tap]\n[ios:X]\n[1 2]\n",
                bridge.home.display()
            )
        );
    }
    #[cfg(windows)]
    assert!(bridge.bin_dir().join("agent-device.cmd").is_file());
}

#[tokio::test]
async fn search_finds_threads_by_their_messages() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "Fix the \"Quoted\" 100%_bug\nplease".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;

    let search = |q: &str| {
        let core = f.core.clone();
        let q = q.to_owned();
        async move {
            match core
                .handle(Request::SearchThreads {
                    query: q,
                    limit: 10,
                })
                .await
                .unwrap()
            {
                Response::SearchHits { hits } => hits,
                other => panic!("{other:?}"),
            }
        }
    };
    // The user's message and the agent's echo both match.
    let hits = search("quoted").await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].thread_id, thread.id);
    assert!(hits[0].from_user);
    assert_eq!(hits[0].count, 2);
    assert_eq!(&hits[0].snippet[hits[0].start..hits[0].end], "Quoted");
    // Quotes, LIKE wildcards and newlines are matched literally.
    assert_eq!(search("\"quoted\" 100%_").await.len(), 1);
    assert_eq!(search("100%x").await.len(), 0);
    assert_eq!(search("bug\nplease").await.len(), 1);
    assert_eq!(search("nowhere").await.len(), 0);
}

#[tokio::test]
async fn spawned_threads_inherit_settings_and_report_back() {
    let f = fixture();
    let parent = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SetPermissionMode {
            thread_id: parent.id.clone(),
            mode: Some(loft_protocol::PermissionMode::AcceptEdits),
        })
        .await
        .unwrap();
    let spawn = |from: ThreadId, prompt: &str| {
        let core = f.core.clone();
        let prompt = prompt.to_owned();
        async move {
            core.handle(Request::SpawnThread {
                from,
                prompt,
                title: None,
                harness: None,
                model: None,
                effort: None,
                permission_mode: None,
                worktree: false,
                top_level: false,
                project: None,
                chat: false,
            })
            .await
        }
    };
    let Response::Thread { thread: child } =
        spawn(parent.id.clone(), "count the files").await.unwrap()
    else {
        panic!()
    };
    let link = child.parent.clone().unwrap();
    assert_eq!(link.thread_id, parent.id);
    assert_eq!(link.kind, loft_protocol::ForkKind::Spawned);
    assert_eq!(child.harness, parent.harness);
    assert_eq!(
        child.permission_mode,
        Some(loft_protocol::PermissionMode::AcceptEdits)
    );
    assert_eq!(child.cwd, parent.cwd);
    assert_eq!(child.title, "count the files");

    // It ran its prompt; the outcome carries the reply and who spawned it.
    wait_for(&f.core, &child.id, turn_done).await;
    let Response::Json { value } = f
        .core
        .handle(Request::ThreadOutcome {
            thread_id: child.id.clone(),
            from: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(value["status"], "idle");
    assert_eq!(value["latest_reply"], "echo: count the files");
    assert_eq!(value["spawned_by"], parent.id.0.as_str());
    // And how its last turn went: timing, tokens and how full its context is.
    let last = &value["last_turn"];
    assert_eq!(last["status"], "completed");
    assert!(last["duration_s"].as_f64().is_some_and(|s| s >= 0.0));
    assert!(
        last["started_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z'))
    );
    assert_eq!(last["tokens"]["input"], 10);
    assert_eq!(last["context"]["tokens"], 1234);
    assert_eq!(last["context"]["window"], 200_000);
    assert_eq!(last["context"]["percent_full"], 0.6);
    let Response::Text { text } = f
        .core
        .handle(Request::ReadThread {
            thread_id: child.id.clone(),
            detail: loft_protocol::ReadDetail::Full,
            from: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(text.contains("### Turn 1 · "), "{text}");
    assert!(text.contains("context 1k of 200k"), "{text}");
    assert!(text.contains("## User · "), "{text}");

    // Spawning nests only so deep.
    let mut from = child.id.clone();
    for _ in 0..2 {
        let Response::Thread { thread } = spawn(from.clone(), "deeper").await.unwrap() else {
            panic!()
        };
        from = thread.id;
    }
    let err = spawn(from, "too deep").await.unwrap_err();
    assert!(err.message.contains("deeper"), "{}", err.message);
    assert!(spawn(parent.id.clone(), "  ").await.is_err());
}

#[tokio::test]
async fn chats_get_a_folder_of_their_own_in_one_project() {
    let f = fixture();
    let chat = || {
        let core = f.core.clone();
        async move {
            match core
                .handle(Request::CreateChat {
                    harness: HarnessId(HarnessId::FAKE.into()),
                })
                .await
                .unwrap()
            {
                Response::Thread { thread } => thread,
                other => panic!("{other:?}"),
            }
        }
    };
    let (a, b) = (chat().await, chat().await);
    assert_eq!(a.project_id, b.project_id);
    let project = f
        .core
        .with_store(|s| s.project(&a.project_id))
        .unwrap()
        .unwrap();
    assert_eq!(project.name, "Chats");
    assert_ne!(a.cwd, b.cwd);
    assert!(a.cwd.ends_with(a.id.as_str()), "{}", a.cwd);
    assert!(std::path::Path::new(&a.cwd).is_dir());
    // It's a thread like any other.
    f.core
        .handle(Request::SendMessage {
            thread_id: a.id.clone(),
            text: "hi".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &a.id, turn_done).await;
}

#[tokio::test]
async fn threads_can_be_spawned_in_another_project_or_as_a_chat() {
    let f = fixture();
    let caller = new_thread(&f.core, f._dir.path()).await;
    let other = tempfile::tempdir().unwrap();
    let Response::Project { project } = f
        .core
        .handle(Request::AddProject {
            path: other.path().to_string_lossy().into_owned(),
            name: Some("Dispatch".into()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let spawn = |project: Option<&str>, chat: bool| {
        let (core, from) = (f.core.clone(), caller.id.clone());
        let project = project.map(str::to_owned);
        async move {
            core.handle(Request::SpawnThread {
                from,
                prompt: "look around".into(),
                title: None,
                harness: None,
                model: None,
                effort: None,
                permission_mode: None,
                worktree: false,
                top_level: false,
                project,
                chat,
            })
            .await
        }
    };
    // By name, case aside: in that project's folder, its own row there.
    let Response::Thread { thread } = spawn(Some("dispatch"), false).await.unwrap() else {
        panic!()
    };
    assert_eq!(thread.project_id, project.id);
    assert_eq!(thread.cwd, project.root_path);
    let link = thread.parent.unwrap();
    assert!(link.detached);
    assert_eq!(link.thread_id, caller.id);
    // As a chat.
    let Response::Thread { thread } = spawn(None, true).await.unwrap() else {
        panic!()
    };
    assert_ne!(thread.project_id, caller.project_id);
    assert!(thread.cwd.ends_with(thread.id.as_str()));
    // An unknown project names the ones there are.
    let err = spawn(Some("nowhere"), false).await.unwrap_err();
    assert!(err.message.contains("Dispatch"), "{}", err.message);
}

#[tokio::test]
async fn new_projects_are_fresh_git_repos() {
    let f = fixture();
    let parent = tempfile::tempdir().unwrap();
    let create = |name: &str| {
        let core = f.core.clone();
        let (parent, name) = (
            parent.path().to_string_lossy().into_owned(),
            name.to_owned(),
        );
        async move {
            core.handle(Request::CreateProject {
                parent: Some(parent),
                name,
                github: false,
            })
            .await
        }
    };
    let Response::Project { project } = create("Fresh Start").await.unwrap() else {
        panic!()
    };
    // Named as typed, in a folder named after it, with a README.
    assert_eq!(project.name, "Fresh Start");
    let root = std::path::Path::new(&project.root_path);
    assert_eq!(root.file_name().unwrap(), "fresh-start");
    assert!(root.join(".git").exists());
    assert!(root.join("README.md").exists());
    // The same name again gets a folder of its own.
    let Response::Project { project: again } = create("Fresh Start").await.unwrap() else {
        panic!()
    };
    assert!(
        again.root_path.ends_with("fresh-start-2"),
        "{}",
        again.root_path
    );
    assert!(create("  ").await.is_err());
}

#[tokio::test]
async fn removing_a_project_deletes_its_threads_not_its_files() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let marker = f._dir.path().join("keep.txt");
    std::fs::write(&marker, "x").unwrap();
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "hi".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    let Response::Project { project } = f
        .core
        .handle(Request::RenameProject {
            project_id: thread.project_id.clone(),
            name: "  Renamed ".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(project.name, "Renamed");
    f.core
        .handle(Request::RemoveProject {
            project_id: thread.project_id.clone(),
        })
        .await
        .unwrap();
    let (projects, threads) = f
        .core
        .with_store(|s| Ok((s.projects()?, s.threads()?)))
        .unwrap();
    assert!(projects.is_empty());
    assert!(threads.is_empty());
    assert!(marker.exists());
    // It can come back.
    let again = new_thread(&f.core, f._dir.path()).await;
    assert_ne!(again.project_id, thread.project_id);
}

#[tokio::test]
async fn project_defaults_shape_new_threads() {
    let f = fixture();
    let first = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SetProjectDefaults {
            project_id: first.project_id.clone(),
            defaults: loft_protocol::ProjectDefaults {
                agent: Some(HarnessId(HarnessId::FAKE.into())),
                model: Some("fast".into()),
                effort: Some("low".into()),
                worktree: Some(false),
            },
        })
        .await
        .unwrap();
    let Response::Thread { thread } = f
        .core
        .handle(Request::CreateThread {
            project_id: first.project_id.clone(),
            harness: HarnessId(HarnessId::FAKE.into()),
            title: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(thread.model.as_deref(), Some("fast"));
    assert_eq!(thread.effort.as_deref(), Some("low"));
    assert_eq!(thread.workspace, ThreadWorkspace::Local);
}

#[tokio::test]
async fn agents_change_settings_and_add_themes() {
    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.toml");
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(config_file.clone()),
            ..Default::default()
        },
    );
    let call = |req: Request| {
        let core = core.clone();
        async move { core.handle(req).await }
    };
    call(Request::ChangeSetting {
        key: "ui.theme".into(),
        value: serde_json::json!("dark"),
        from: None,
    })
    .await
    .unwrap();
    call(Request::ChangeSetting {
        key: "harness.codex.default_model".into(),
        value: serde_json::json!("gpt-6"),
        from: None,
    })
    .await
    .unwrap();
    let text = std::fs::read_to_string(&config_file).unwrap();
    assert!(text.contains("theme = \"dark\""), "{text}");
    assert!(text.contains("default_model = \"gpt-6\""), "{text}");
    // Unknown keys and wrong values are refused.
    for (key, value) in [
        ("ui.nope", serde_json::json!(1)),
        ("ui.theme", serde_json::json!("purple")),
        ("ui.palette", serde_json::json!("custom:missing")),
    ] {
        assert!(
            call(Request::ChangeSetting {
                key: key.into(),
                value,
                from: None,
            })
            .await
            .is_err()
        );
    }
    // A theme, saved and switched to.
    let theme = r##"name = "Ember"
[dark]
background = "#1a1110"
foreground = "#f5e6e0"
accent = "#ff7a45"
[light]
background = "#fffaf7"
foreground = "#2a1a14"
accent = "#d9480f"
"##;
    call(Request::SaveTheme {
        toml: theme.into(),
        select: true,
        id: None,
    })
    .await
    .unwrap();
    assert!(dir.path().join("themes/ember.toml").exists());
    // Under a given id: only a plain name, never a path.
    call(Request::SaveTheme {
        toml: theme.into(),
        select: false,
        id: Some("custom:ember-2".into()),
    })
    .await
    .unwrap();
    assert!(dir.path().join("themes/ember-2.toml").exists());
    call(Request::DeleteTheme {
        id: "custom:ember-2".into(),
    })
    .await
    .unwrap();
    assert!(!dir.path().join("themes/ember-2.toml").exists());
    for id in ["custom:../ember", "custom:a/b", "custom:", "../../x"] {
        assert!(
            call(Request::SaveTheme {
                toml: theme.into(),
                select: false,
                id: Some(id.into()),
            })
            .await
            .is_err(),
            "{id}"
        );
    }
    let text = std::fs::read_to_string(&config_file).unwrap();
    assert!(text.contains("palette = \"custom:ember\""), "{text}");
    assert!(
        call(Request::SaveTheme {
            toml: theme.replace("#ff7a45", "orange"),
            select: false,
            id: None,
        })
        .await
        .is_err()
    );
    // Reading them back.
    let Response::Json { value } = call(Request::GetSettings).await.unwrap() else {
        panic!()
    };
    assert_eq!(value["current"]["ui"]["theme"], "dark");
    assert_eq!(value["themes"]["custom"][0]["id"], "custom:ember");
}

#[tokio::test]
async fn expired_archived_threads_are_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = loft_config::Config::default();
    config.threads.delete_archived_after_days = 7;
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            attachments_dir: dir.path().join("attachments"),
            config,
            ..Default::default()
        },
    );
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let old = new_thread(&core, &project_dir).await;
    let recent = new_thread(&core, &project_dir).await;
    let active = new_thread(&core, &project_dir).await;
    let images = dir.path().join("attachments").join(old.id.as_str());
    std::fs::create_dir_all(&images).unwrap();
    std::fs::write(images.join("a.png"), b"png").unwrap();
    for t in [&old, &recent] {
        core.handle(Request::ArchiveThread {
            thread_id: t.id.clone(),
            force: false,
        })
        .await
        .unwrap();
    }
    // `old` was archived eight days ago; `active` was last touched then.
    let eight_days = 8 * 24 * 60 * 60 * 1000;
    for id in [&old.id, &active.id] {
        let mut t = core.load_thread(id).unwrap();
        t.updated_at_ms -= eight_days;
        core.commit(vec![Event::ThreadUpdated { thread: t }])
            .unwrap();
    }

    assert_eq!(core.delete_expired_archived().await, 1);
    let left: Vec<ThreadId> = core
        .with_store(|s| s.threads())
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert!(!left.contains(&old.id));
    assert!(left.contains(&recent.id) && left.contains(&active.id));
    assert!(!images.exists(), "its attachments went too");

    // 0 = never.
    let mut t = core.load_thread(&recent.id).unwrap();
    t.updated_at_ms -= eight_days;
    core.commit(vec![Event::ThreadUpdated { thread: t }])
        .unwrap();
    core.config
        .write()
        .unwrap()
        .threads
        .delete_archived_after_days = 0;
    assert_eq!(core.delete_expired_archived().await, 0);
}

fn views(items: &[Item]) -> Vec<&Item> {
    items
        .iter()
        .filter(|i| matches!(&i.body, ItemBody::ToolCall { tool, .. } if loft_view::is_tool(tool)))
        .collect()
}

#[tokio::test]
async fn a_view_written_slowly_is_kept_whole() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let mut bus = f.core.subscribe();
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "ui:stream:approach".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;

    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    let shown = views(&items);
    assert_eq!(shown.len(), 1);
    let ItemBody::ToolCall {
        input, is_error, ..
    } = &shown[0].body
    else {
        panic!()
    };
    // As the agent finished it: all of the page, nothing marking it partial.
    assert_eq!(*input, loft_view::samples::get("approach").unwrap());
    assert!(!is_error && shown[0].status == ItemStatus::Completed);
    // What was half-written never went to the log: the item was recorded
    // when it started, when its input was whole, and when it finished.
    let mut records = 0;
    while let Ok(msg) = bus.try_recv() {
        if let BusMsg::Event(env) = msg
            && matches!(&env.event, loft_protocol::Event::ItemUpserted { item } if item.id == shown[0].id)
        {
            records += 1;
        }
    }
    assert_eq!(records, 3);
}

#[tokio::test]
async fn a_view_the_harness_never_reported_gets_an_item() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    // The bridge's word is all there is (the call ran inside another tool).
    let shown = f
        .core
        .handle(Request::ShowView {
            thread_id: thread.id.clone(),
            title: Some("Sizes".into()),
            html: "<p>hello</p>".into(),
        })
        .await
        .unwrap();
    let Response::Json { value } = shown else {
        panic!()
    };
    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    let made = views(&items);
    assert_eq!(made.len(), 1);
    assert_eq!(value["item_id"], made[0].id.0);
    assert!(
        matches!(&made[0].body, ItemBody::ToolCall { input, output, .. }
        if input["html"] == "<p>hello</p>" && input["title"] == "Sizes" && output.is_some())
    );
    assert_eq!(made[0].status, ItemStatus::Completed);
    // No browser here to load it in: the agent is told it wasn't checked.
    assert_eq!(value["problems"], serde_json::json!([]));
    assert!(value["unchecked"].is_string(), "{value}");

    // A page the tool wouldn't take is turned down before anything is made.
    let refused = f
        .core
        .handle(Request::ShowView {
            thread_id: thread.id.clone(),
            title: None,
            html: "   ".into(),
        })
        .await
        .unwrap_err();
    assert!(refused.message.contains("empty"), "{}", refused.message);
    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(views(&items).len(), 1);

    // Its page can't be opened for something that isn't a view.
    let not_a_view = f
        .core
        .handle(Request::ViewOpen {
            thread_id: thread.id.clone(),
            item_id: loft_protocol::ItemId::new(),
            width: 600,
            scale: 1.0,
            theme: Default::default(),
        })
        .await
        .unwrap_err();
    assert_eq!(not_a_view.code, loft_protocol::ErrorCode::NotFound);
}

#[tokio::test]
async fn a_message_after_idle_compacts_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = loft_config::Config::default();
    // Any pause counts as idle; the fake agent reports 1,234 tokens.
    config.threads.compact_idle_minutes = 0;
    config.threads.compact_min_tokens = 1_000;
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            config,
            ..Default::default()
        },
    );
    let thread = new_thread(&core, dir.path()).await;
    let send = |text: &str| Request::SendMessage {
        thread_id: thread.id.clone(),
        text: text.into(),
        attachments: vec![],
    };
    // A first message: nothing to compact yet.
    core.handle(send("first")).await.unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    core.handle(send("second")).await.unwrap();
    wait_for(&core, &thread.id, |_, turns| {
        turns.len() == 2 && turns[1].status.is_terminal()
    })
    .await;
    let (_, turns, items, _) = thread_snapshot(&core, &thread.id);
    assert_eq!(turns[1].status, TurnStatus::Completed);
    let said: Vec<String> = items
        .iter()
        .filter(|i| i.turn_id.as_ref() == Some(&turns[1].id))
        .filter_map(|i| match &i.body {
            ItemBody::UserMessage { text, .. } => Some(format!("user: {text}")),
            ItemBody::Notice { text, .. } => Some(format!("notice: {text}")),
            ItemBody::AssistantMessage { text } => Some(format!("agent: {text}")),
            _ => None,
        })
        .collect();
    // The agent compacted, then got the message, all in one turn.
    assert_eq!(said.len(), 4, "{said:?}");
    assert_eq!(said[0], "user: second");
    assert!(said[1].starts_with("notice: Compacting first: idle for 0 min, 1K tokens"));
    assert_eq!(said[2], "agent: echo: /compact");
    assert_eq!(said[3], "agent: echo: second");
    // The first turn had nothing before it to compact.
    assert!(
        !items
            .iter()
            .any(|i| i.turn_id.as_ref() == Some(&turns[0].id)
                && matches!(&i.body, ItemBody::Notice { .. }))
    );
    // Asking for a compaction yourself doesn't get one ahead of it.
    core.handle(send("/compact")).await.unwrap();
    wait_for(&core, &thread.id, |_, turns| {
        turns.len() == 3 && turns[2].status.is_terminal()
    })
    .await;
    let (_, turns, items, _) = thread_snapshot(&core, &thread.id);
    let replies: Vec<&str> = items
        .iter()
        .filter(|i| i.turn_id.as_ref() == Some(&turns[2].id))
        .filter_map(|i| match &i.body {
            ItemBody::AssistantMessage { text } => Some(text.as_str()),
            ItemBody::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(replies, ["echo: /compact"]);
}

/// Subagents launched in the background stay "in progress" from their
/// launch until they finish: through the end of the turn, and between
/// their steps, when nothing of theirs is running.
#[tokio::test]
async fn a_background_subagent_is_open_until_it_finishes() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let mut bus = f.core.subscribe();
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "bgagents quick".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;

    let agents = |items: &[Item]| -> Vec<Item> {
        items
            .iter()
            .filter(|i| {
                matches!(&i.body, ItemBody::ToolCall { tool_kind, .. }
                    if *tool_kind == loft_protocol::ToolKind::Subagent)
            })
            .cloned()
            .collect()
    };
    let (thread_now, turns, items, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert_eq!(thread_now.waiting_on.len(), 3);
    let launched = agents(&items);
    assert_eq!(launched.len(), 3);
    for agent in &launched {
        assert_eq!(agent.status, ItemStatus::InProgress, "{agent:?}");
        assert!(
            matches!(&agent.body, ItemBody::ToolCall { output: Some(out), .. }
            if out.starts_with("Async agent launched"))
        );
    }

    // The turn is over, but an update would take the agents down with the
    // daemon: it waits for them.
    assert!(f.core.is_busy());
    wait_for(&f.core, &thread.id, |t, _| t.waiting_on.is_empty()).await;
    assert!(!f.core.is_busy());
    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    for agent in agents(&items) {
        assert_eq!(agent.status, ItemStatus::Completed);
        let steps: Vec<&Item> = items
            .iter()
            .filter(|i| i.parent_id.as_ref() == Some(&agent.id))
            .collect();
        assert!(steps.len() >= 3, "{steps:?}");
        assert!(steps.iter().all(|s| s.status == ItemStatus::Completed));
    }
    // Never "done" and then at work again.
    let mut ended: std::collections::HashSet<ItemId> = Default::default();
    while let Ok(msg) = bus.try_recv() {
        if let BusMsg::Event(env) = msg
            && let Event::ItemUpserted { item } = &env.event
            && launched.iter().any(|a| a.id == item.id)
        {
            assert!(!ended.contains(&item.id), "reopened: {item:?}");
            if item.status != ItemStatus::InProgress {
                ended.insert(item.id.clone());
            }
        }
    }
    assert_eq!(ended.len(), 3);
}

/// A subagent that finished (or was stopped) and is sent a message works
/// again: its item, from an earlier turn, is in progress until it ends anew.
#[tokio::test]
async fn a_subagent_sent_a_message_after_it_ended_works_again() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let send = |text: &str| {
        f.core.handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: text.into(),
            attachments: vec![],
        })
    };
    send("bgagents quick").await.unwrap();
    wait_for(&f.core, &thread.id, |t, turns| {
        t.waiting_on.is_empty() && turns.len() == 1 && turn_done(t, turns)
    })
    .await;
    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    let first = items
        .iter()
        .find(
            |i| matches!(&i.body, ItemBody::ToolCall { title, .. } if title == "Audit the daemon"),
        )
        .cloned()
        .unwrap();
    assert_eq!(first.status, ItemStatus::Completed);

    let mut bus = f.core.subscribe();
    send("bgresume").await.unwrap();
    wait_for(&f.core, &thread.id, |t, turns| {
        turns.len() == 2 && turn_done(t, turns)
    })
    .await;
    let mut seen = Vec::new();
    while let Ok(msg) = bus.try_recv() {
        if let BusMsg::Event(env) = msg
            && let Event::ItemUpserted { item } = &env.event
            && item.id == first.id
        {
            seen.push(item.status);
        }
    }
    assert_eq!(seen, [ItemStatus::InProgress, ItemStatus::Completed]);
    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    assert!(items.iter().any(|i| i.parent_id.as_ref() == Some(&first.id)
        && matches!(&i.body, ItemBody::AssistantMessage { text } if text.starts_with("Again"))));
}

/// A session that goes away takes its background subagents with it.
#[tokio::test]
async fn a_background_subagent_ends_with_its_session() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "bgagents".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, turn_done).await;
    // A setting the running session can't take live: it restarts.
    f.core
        .handle(Request::SetEffort {
            thread_id: thread.id.clone(),
            effort: Some("high".into()),
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| t.waiting_on.is_empty()).await;
    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    let open: Vec<&Item> = items
        .iter()
        .filter(|i| i.status == ItemStatus::InProgress)
        .collect();
    assert!(open.is_empty(), "{open:?}");
    assert!(items.iter().any(|i| i.status == ItemStatus::Declined
        && matches!(&i.body, ItemBody::ToolCall { tool_kind, .. }
            if *tool_kind == loft_protocol::ToolKind::Subagent)));
}

fn automation_of(core: &Core, id: &loft_protocol::AutomationId) -> loft_protocol::Automation {
    core.with_store(|s| s.automation(id)).unwrap().unwrap()
}

#[tokio::test]
async fn automations_start_threads_on_schedule() {
    use loft_protocol::{AutomationSpec, Schedule};
    let f = fixture();
    let project = new_thread(&f.core, f._dir.path()).await.project_id;
    let spec = |schedule: Schedule| AutomationSpec {
        name: "Nightly check".into(),
        prompt: "check the build".into(),
        project_id: project.clone(),
        schedule,
        enabled: true,
        harness: Some(HarnessId(HarnessId::FAKE.into())),
        model: None,
        effort: None,
        permission_mode: Some(PermissionMode::FullAccess),
        worktree: false,
        reuse_thread: false,
    };
    let save = |spec: AutomationSpec| {
        f.core.handle(Request::SaveAutomation {
            id: None,
            spec,
            from: None,
        })
    };

    // Checked before it is kept.
    let mut empty = spec(Schedule::Interval { minutes: 5 });
    empty.prompt = "  ".into();
    assert!(save(empty).await.is_err());
    assert!(
        save(spec(Schedule::Cron {
            expr: "0 25 * * *".into()
        }))
        .await
        .is_err()
    );

    let before = now_ms();
    let Response::Automation { automation: a } =
        save(spec(Schedule::Interval { minutes: 5 })).await.unwrap()
    else {
        panic!()
    };
    let next = a.next_run_at_ms.unwrap();
    assert!(next >= before + 5 * 60_000 && next <= now_ms() + 5 * 60_000);
    let Snapshot::Workspace { automations, .. } = f.core.snapshot(&Topic::Workspace).unwrap()
    else {
        panic!()
    };
    assert_eq!(automations, vec![a.clone()]);

    // Run now: a thread of its own, named after it, sent its prompt.
    let Response::Thread { thread } = f
        .core
        .handle(Request::RunAutomation { id: a.id.clone() })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(thread.automation_id.as_ref(), Some(&a.id));
    assert_eq!(thread.title, "Nightly check");
    assert_eq!(thread.permission_mode, Some(PermissionMode::FullAccess));
    wait_for(&f.core, &thread.id, turn_done).await;
    let (_, _, items, _) = thread_snapshot(&f.core, &thread.id);
    assert!(
        matches!(&items[1].body, ItemBody::AssistantMessage { text } if text == "echo: check the build")
    );
    let ran = automation_of(&f.core, &a.id);
    assert_eq!(ran.last_thread_id.as_ref(), Some(&thread.id));
    assert_eq!(
        ran.next_run_at_ms,
        Some(next),
        "run now leaves the schedule"
    );

    // Due (as after a night with the Mac shut): the scheduler runs it once.
    let mut due = ran.clone();
    due.next_run_at_ms = Some(now_ms() - 3 * 60 * 60_000);
    f.core
        .commit(vec![Event::AutomationUpdated { automation: due }])
        .unwrap();
    let upcoming = f.core.run_due().await.unwrap();
    assert!(upcoming > now_ms() + 4 * 60_000);
    let mut second = None;
    for _ in 0..300 {
        let a = automation_of(&f.core, &a.id);
        if a.last_thread_id.as_ref().is_some_and(|t| t != &thread.id) {
            second = a.last_thread_id;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = second.expect("a second run");
    wait_for(&f.core, &second, turn_done).await;
    // Not due again until its next time.
    f.core.run_due().await;
    let runs = f
        .core
        .with_store(|s| s.threads())
        .unwrap()
        .into_iter()
        .filter(|t| t.automation_id.as_ref() == Some(&a.id))
        .count();
    assert_eq!(runs, 2);

    // Paused: no next run; resumed: one again.
    f.core
        .handle(Request::SetAutomationEnabled {
            id: a.id.clone(),
            enabled: false,
        })
        .await
        .unwrap();
    assert_eq!(automation_of(&f.core, &a.id).next_run_at_ms, None);
    f.core
        .handle(Request::SetAutomationEnabled {
            id: a.id.clone(),
            enabled: true,
        })
        .await
        .unwrap();
    assert!(automation_of(&f.core, &a.id).next_run_at_ms.is_some());

    // A one-off pauses itself once it has run.
    let Response::Automation { automation: once } = save(spec(Schedule::Once {
        at_ms: now_ms() + 60_000,
    }))
    .await
    .unwrap() else {
        panic!()
    };
    let mut due = once.clone();
    due.next_run_at_ms = Some(now_ms() - 1);
    f.core
        .commit(vec![Event::AutomationUpdated { automation: due }])
        .unwrap();
    f.core.run_due().await;
    let once = automation_of(&f.core, &once.id);
    assert!(!once.spec.enabled && once.next_run_at_ms.is_none());
    for _ in 0..300 {
        if automation_of(&f.core, &once.id).last_thread_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Deleted with its project (its runs' threads too).
    f.core
        .handle(Request::DeleteAutomation { id: a.id.clone() })
        .await
        .unwrap();
    assert!(
        f.core
            .with_store(|s| s.automation(&a.id))
            .unwrap()
            .is_none()
    );
    f.core
        .handle(Request::RemoveProject {
            project_id: project.clone(),
        })
        .await
        .unwrap();
    assert!(f.core.with_store(|s| s.automations()).unwrap().is_empty());
}

fn queue_of(core: &Core, id: &ThreadId) -> Vec<loft_protocol::QueuedMessage> {
    match core.snapshot(&Topic::Thread(id.clone())).unwrap() {
        Snapshot::Thread { queue, .. } => queue,
        _ => panic!(),
    }
}

fn user_messages(core: &Core, id: &ThreadId) -> Vec<String> {
    let (_, _, items, _) = thread_snapshot(core, id);
    items
        .iter()
        .filter_map(|i| match &i.body {
            ItemBody::UserMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

async fn enqueue(core: &Arc<Core>, id: &ThreadId, text: &str) {
    core.handle(Request::Enqueue {
        thread_id: id.clone(),
        text: text.into(),
        attachments: vec![],
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn queued_messages_go_one_per_completed_turn_in_their_order() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    // Nothing running and nothing ahead: it is simply sent.
    enqueue(&f.core, &thread.id, "slow one two three four five six").await;
    assert!(queue_of(&f.core, &thread.id).is_empty());
    enqueue(&f.core, &thread.id, "second").await;
    enqueue(&f.core, &thread.id, "third").await;
    enqueue(&f.core, &thread.id, "dropped").await;
    let queue = queue_of(&f.core, &thread.id);
    let texts: Vec<&str> = queue.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["second", "third", "dropped"]);
    // Reordered and taken out by id.
    f.core
        .handle(Request::MoveQueued {
            thread_id: thread.id.clone(),
            id: queue[1].id,
            to: queue[0].id,
        })
        .await
        .unwrap();
    f.core
        .handle(Request::Dequeue {
            thread_id: thread.id.clone(),
            id: queue[2].id,
        })
        .await
        .unwrap();
    let texts: Vec<String> = queue_of(&f.core, &thread.id)
        .into_iter()
        .map(|m| m.text)
        .collect();
    assert_eq!(texts, ["third", "second"]);

    wait_for(&f.core, &thread.id, |_, turns| {
        turns.len() == 3 && turns[2].status.is_terminal()
    })
    .await;
    assert_eq!(
        user_messages(&f.core, &thread.id),
        ["slow one two three four five six", "third", "second"]
    );
    assert!(queue_of(&f.core, &thread.id).is_empty());
}

#[tokio::test]
async fn a_failed_turn_holds_the_queue_and_a_restart_keeps_it() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "slow and then fail".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    enqueue(&f.core, &thread.id, "after that one").await;
    enqueue(&f.core, &thread.id, "and then this").await;
    wait_for(&f.core, &thread.id, turn_done).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (_, turns, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns.len(), 1, "nothing was sent after a failed turn");
    assert_eq!(turns[0].status, TurnStatus::Failed);
    assert_eq!(queue_of(&f.core, &thread.id).len(), 2);

    // The daemon restarts: the queue is still there, and still waits.
    let core2 = Core::new(
        Store::open(&f.db).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            secrets_dir: f._dir.path().join("secrets"),
            ..Default::default()
        },
    );
    core2.recover().unwrap();
    let queue = queue_of(&core2, &thread.id);
    assert_eq!(queue.len(), 2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(thread_snapshot(&core2, &thread.id).1.len(), 1);

    // Sent by hand, the first starts a turn, and the rest follow it.
    core2
        .handle(Request::SendQueued {
            thread_id: thread.id.clone(),
            id: queue[0].id,
        })
        .await
        .unwrap();
    wait_for(&core2, &thread.id, |_, turns| {
        turns.len() == 3 && turns[2].status.is_terminal()
    })
    .await;
    assert_eq!(
        user_messages(&core2, &thread.id),
        ["slow and then fail", "after that one", "and then this"]
    );
    assert!(queue_of(&core2, &thread.id).is_empty());
}

#[tokio::test]
async fn a_queued_message_can_go_into_the_running_turn() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    enqueue(&f.core, &thread.id, "slow one two three four five six").await;
    enqueue(&f.core, &thread.id, "now, please").await;
    enqueue(&f.core, &thread.id, "later").await;
    let queue = queue_of(&f.core, &thread.id);
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.core
        .handle(Request::SendQueued {
            thread_id: thread.id.clone(),
            id: queue[0].id,
        })
        .await
        .unwrap();
    let left: Vec<String> = queue_of(&f.core, &thread.id)
        .into_iter()
        .map(|m| m.text)
        .collect();
    assert_eq!(left, ["later"]);
    // Gone by now: asking again says so.
    let err = f
        .core
        .handle(Request::SendQueued {
            thread_id: thread.id.clone(),
            id: queue[0].id,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    wait_for(&f.core, &thread.id, |_, turns| {
        turns.len() == 2 && turns[1].status.is_terminal()
    })
    .await;
    // The steered one joined the first turn; the other got its own.
    let (_, turns, items, _) = thread_snapshot(&f.core, &thread.id);
    let turn_of = |text: &str| {
        items
            .iter()
            .find(|i| matches!(&i.body, ItemBody::UserMessage { text: t, .. } if t == text))
            .and_then(|i| i.turn_id.clone())
    };
    assert_eq!(turn_of("now, please"), Some(turns[0].id.clone()));
    assert_eq!(turn_of("later"), Some(turns[1].id.clone()));
}

#[tokio::test]
async fn a_limit_stop_shows_on_the_thread_and_carries_on_at_the_reset() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let resume = |on: bool| {
        f.core.handle(Request::ResumeAtReset {
            thread_id: thread.id.clone(),
            on,
        })
    };
    // Not stopped by a limit: nothing to carry on from.
    assert_eq!(resume(true).await.unwrap_err().code, ErrorCode::Conflict);

    let before = now_ms();
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "do the work limit:3600".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    enqueue(&f.core, &thread.id, "then this").await;
    wait_for(&f.core, &thread.id, turn_done).await;
    let (now, turns, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns[0].status, TurnStatus::Failed);
    let limit = now.limit.expect("the thread says a limit stopped it");
    let resets = limit.resets_at_ms.unwrap();
    assert!((before + 3_600_000..=now_ms() + 3_600_000).contains(&resets));
    assert!(!limit.resume, "off unless asked for");

    // Before the reset nothing happens; after it (and a margin) it goes on.
    resume(true).await.unwrap();
    assert!(thread_snapshot(&f.core, &thread.id).0.limit.unwrap().resume);
    assert_eq!(f.core.resume_due(resets - 1), Some(resets + 60_000));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(thread_snapshot(&f.core, &thread.id).1.len(), 1);
    assert_eq!(f.core.resume_due(resets + 60_000), None);
    // The turn that carries on, then what was queued behind the stop.
    wait_for(&f.core, &thread.id, |_, turns| {
        turns.len() == 3 && turns[2].status.is_terminal()
    })
    .await;
    let (now, turns, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(turns[1].status, TurnStatus::Completed);
    assert_eq!(now.limit, None);
    assert_eq!(
        user_messages(&f.core, &thread.id),
        [
            "do the work limit:3600",
            "Continue where you left off.",
            "then this"
        ]
    );

    // A limit that doesn't say when it resets can't be waited for.
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "limit again".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |_, turns| {
        turns.len() == 4 && turns[3].status.is_terminal()
    })
    .await;
    let limit = thread_snapshot(&f.core, &thread.id).0.limit.unwrap();
    assert_eq!(limit.resets_at_ms, None);
    assert_eq!(resume(true).await.unwrap_err().code, ErrorCode::Conflict);
    // The user's next message clears it.
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "fine now".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    assert_eq!(thread_snapshot(&f.core, &thread.id).0.limit, None);
}

#[tokio::test]
async fn limited_threads_carry_on_by_themselves_when_set_to_and_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let mut config = loft_config::Config::default();
    config.threads.resume_at_reset = true;
    let opts = || CoreOptions {
        flush_interval: Duration::from_millis(20),
        config: config.clone(),
        ..Default::default()
    };
    let core = Core::new(
        Store::open(&db).unwrap(),
        vec![Arc::new(FakeHarness)],
        opts(),
    );
    let thread = new_thread(&core, dir.path()).await;
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "limit:3600".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    let limit = thread_snapshot(&core, &thread.id).0.limit.unwrap();
    assert!(limit.resume, "the setting arms it");
    let resets = limit.resets_at_ms.unwrap();

    // A daemon started after the reset passed acts on it.
    let core2 = Core::new(
        Store::open(&db).unwrap(),
        vec![Arc::new(FakeHarness)],
        opts(),
    );
    core2.recover().unwrap();
    let task = core2.spawn_limit_resumes();
    assert_eq!(core2.resume_due(resets + 60_000), None);
    wait_for(&core2, &thread.id, |_, turns| {
        turns.len() == 2 && turns[1].status.is_terminal()
    })
    .await;
    task.abort();
    assert_eq!(thread_snapshot(&core2, &thread.id).0.limit, None);
}

#[tokio::test]
async fn stopping_a_thread_stops_the_threads_it_spawned() {
    let f = fixture();
    let parent = new_thread(&f.core, f._dir.path()).await;
    let spawn = |top_level: bool| {
        let (core, from) = (f.core.clone(), parent.id.clone());
        async move {
            let Response::Thread { thread } = core
                .handle(Request::SpawnThread {
                    from,
                    prompt: "slow a b c".into(),
                    title: None,
                    harness: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                    worktree: false,
                    top_level,
                    project: None,
                    chat: false,
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            thread
        }
    };
    f.core
        .handle(Request::SendMessage {
            thread_id: parent.id.clone(),
            text: "slow one two three four five six".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    let child = spawn(false).await;
    let own = spawn(true).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    f.core
        .handle(Request::Interrupt {
            thread_id: parent.id.clone(),
        })
        .await
        .unwrap();
    for id in [&parent.id, &child.id, &own.id] {
        wait_for(&f.core, id, turn_done).await;
    }
    let status = |id: &ThreadId| thread_snapshot(&f.core, id).1[0].status;
    assert_eq!(status(&parent.id), TurnStatus::Interrupted);
    assert_eq!(status(&child.id), TurnStatus::Interrupted);
    // Started as a thread of its own: it isn't the parent's to stop.
    assert_eq!(status(&own.id), TurnStatus::Completed);
}

#[tokio::test]
async fn a_suggested_next_message_lasts_until_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(config.clone()),
            flush_interval: Duration::from_millis(20),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, dir.path()).await;
    let send = |text: &str| Request::SendMessage {
        thread_id: thread.id.clone(),
        text: text.into(),
        attachments: vec![],
    };
    core.handle(send("add a flag suggest:run the tests"))
        .await
        .unwrap();
    wait_for(&core, &thread.id, |t, _| {
        t.suggestion.as_deref() == Some("run the tests")
    })
    .await;
    let (t, ..) = thread_snapshot(&core, &thread.id);
    assert_eq!(t.status, ThreadStatus::Idle);

    // Sending anything (the suggestion or not) takes it away.
    core.handle(send("something else")).await.unwrap();
    wait_for(&core, &thread.id, |_, turns| turns.len() == 2).await;
    let (t, ..) = thread_snapshot(&core, &thread.id);
    assert_eq!(t.suggestion, None);
    wait_for(&core, &thread.id, turn_done).await;

    // Turned off: none is offered.
    std::fs::write(&config, "[threads]\nsuggest_next = false\n").unwrap();
    core.handle(Request::ReloadConfig).await.unwrap();
    core.handle(send("again suggest:commit it")).await.unwrap();
    wait_for(&core, &thread.id, |_, turns| {
        turns.len() == 3 && turns[2].status.is_terminal()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (t, ..) = thread_snapshot(&core, &thread.id);
    assert_eq!(t.suggestion, None);
}

#[tokio::test]
async fn a_tab_handed_to_the_person_marks_the_thread_until_it_is_over() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let handle = f.core.thread_handle(&thread.id).unwrap();
    handle
        .send(ThreadCmd::Handover {
            reason: Some("Sign in to GitHub".into()),
        })
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.status == ThreadStatus::WaitingApproval
            && t.handover.as_deref() == Some("Sign in to GitHub")
    })
    .await;
    // Two tabs handed over: the first one done isn't the end of it.
    handle
        .send(ThreadCmd::Handover {
            reason: Some("Pay".into()),
        })
        .unwrap();
    handle.send(ThreadCmd::Handover { reason: None }).unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.handover.as_deref() == Some("Pay")
    })
    .await;
    let (t, _, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(t.status, ThreadStatus::WaitingApproval);
    handle.send(ThreadCmd::Handover { reason: None }).unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.status == ThreadStatus::Idle && t.handover.is_none()
    })
    .await;
    // One left over when the daemon stopped is gone when it starts again.
    handle
        .send(ThreadCmd::Handover {
            reason: Some("Captcha".into()),
        })
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| t.handover.is_some()).await;
    f.core.recover().unwrap();
    let thread = f
        .core
        .with_store(|s| s.thread(&thread.id))
        .unwrap()
        .unwrap();
    assert_eq!(thread.handover, None);
    assert_eq!(thread.status, ThreadStatus::Idle);
}

/// What an agent's tab tools answer with no browser to run: the status says
/// why, and nothing is handed over or opened under a bad name.
#[tokio::test]
async fn tab_tools_without_a_browser() {
    use loft_page_script::{BrowserCommand, TabsOp};
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let status = f
        .core
        .browser_call(&thread.id, None, BrowserCommand::Status)
        .await
        .unwrap();
    assert_eq!(status.value["browser"]["available"], false);
    assert_eq!(status.value["browser"]["running"], false);
    assert!(status.value["browser"]["problem"].is_string());
    assert_eq!(status.value["tabs"], serde_json::json!([]));
    let tabs = |op, name: Option<&str>, origins: Vec<String>| BrowserCommand::Tabs {
        op,
        name: name.map(str::to_owned),
        url: None,
        allowed_origins: origins,
        read_only: false,
        all: false,
    };
    let list = f
        .core
        .browser_call(&thread.id, None, tabs(TabsOp::List, None, Vec::new()))
        .await
        .unwrap();
    assert_eq!(list.value["tabs"], serde_json::json!([]));
    let named = f
        .core
        .browser_call(
            &thread.id,
            None,
            tabs(TabsOp::New, Some("Not A Name"), Vec::new()),
        )
        .await
        .unwrap_err();
    assert_eq!(named.code, ErrorCode::BadRequest);
    let origins = f
        .core
        .browser_call(&thread.id, None, tabs(TabsOp::New, None, vec!["*".into()]))
        .await
        .unwrap_err();
    assert_eq!(origins.code, ErrorCode::BadRequest);
    let handed = f
        .core
        .browser_call(
            &thread.id,
            None,
            BrowserCommand::Handoff {
                reason: "Sign in".into(),
                timeout_secs: Some(1),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(handed.code, ErrorCode::NotFound);
    assert!(
        handed.message.contains("no browser tab"),
        "{}",
        handed.message
    );
    let unknown = f
        .core
        .browser_call(&thread.id, Some("docs"), BrowserCommand::snapshot())
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);
    assert!(unknown.message.contains("`docs`"), "{}", unknown.message);
    // The thread's status is untouched by any of it.
    let (t, _, _, _) = thread_snapshot(&f.core, &thread.id);
    assert_eq!(t.status, ThreadStatus::Idle);
}

/// Agentloft's tools are allowed without asking in every mode, so through
/// them an agent never gets more than its own thread's permission mode.
#[tokio::test]
async fn agents_never_grant_more_than_their_own_mode() {
    use loft_protocol::{AutomationSpec, Schedule};
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(dir.path().join("config.toml")),
            flush_interval: Duration::from_millis(20),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, &work).await;
    let set_mode = |mode: PermissionMode| {
        core.handle(Request::SetPermissionMode {
            thread_id: thread.id.clone(),
            mode: Some(mode),
        })
    };
    set_mode(PermissionMode::ReadOnly).await.unwrap();
    let forbidden = |r: CoreResult<Response>| matches!(r, Err(e) if e.code == ErrorCode::Forbidden);
    let spawn = |mode: Option<PermissionMode>| {
        core.handle(Request::SpawnThread {
            from: thread.id.clone(),
            prompt: "look around".into(),
            title: None,
            harness: None,
            model: None,
            effort: None,
            permission_mode: mode,
            worktree: false,
            top_level: false,
            project: None,
            chat: false,
        })
    };
    let setting = |key: &str, value: serde_json::Value, from: Option<ThreadId>| {
        core.handle(Request::ChangeSetting {
            key: key.into(),
            value,
            from,
        })
    };
    let automation = |mode: Option<PermissionMode>| {
        core.handle(Request::SaveAutomation {
            id: None,
            spec: AutomationSpec {
                name: "Nightly".into(),
                prompt: "check the build".into(),
                project_id: thread.project_id.clone(),
                schedule: Schedule::Interval { minutes: 60 },
                enabled: false,
                harness: Some(HarnessId(HarnessId::FAKE.into())),
                model: None,
                effort: None,
                permission_mode: mode,
                worktree: false,
                reuse_thread: false,
            },
            from: Some(thread.id.clone()),
        })
    };
    let me = Some(thread.id.clone());

    // A read-only thread starts nothing that may do more.
    assert!(forbidden(spawn(Some(PermissionMode::FullAccess)).await));
    let Response::Thread { thread: child } = spawn(None).await.unwrap() else {
        panic!()
    };
    assert_eq!(child.permission_mode, Some(PermissionMode::ReadOnly));
    assert!(forbidden(
        automation(Some(PermissionMode::FullAccess)).await
    ));
    // Unset: the agent's default, which asks.
    assert!(forbidden(automation(None).await));
    // Within its mode, the person is asked first.
    let (made, _) = tokio::join!(
        automation(Some(PermissionMode::ReadOnly)),
        answer_agent(&core, &thread.id, DecisionKind::AllowOnce)
    );
    made.unwrap();

    // Nor changes what runs, or the default mode of new threads upward.
    for (key, value) in [
        ("harness.claude.path", serde_json::json!("/tmp/not-claude")),
        (
            "harness.claude.extra_args",
            serde_json::json!(["--settings", "{}"]),
        ),
        (
            "harness.claude.env",
            serde_json::json!({"NODE_OPTIONS": "--import=x"}),
        ),
        ("browser.executable", serde_json::json!("/tmp/not-chrome")),
        (
            "harness.codex.default_permission_mode",
            serde_json::json!("full-access"),
        ),
    ] {
        assert!(forbidden(setting(key, value, me.clone()).await), "{key}");
    }
    let (set, _) = tokio::join!(
        setting("ui.theme", serde_json::json!("dark"), me.clone()),
        answer_agent(&core, &thread.id, DecisionKind::AllowOnce)
    );
    set.unwrap();
    let (set, _) = tokio::join!(
        setting(
            "harness.codex.default_permission_mode",
            serde_json::json!("read-only"),
            me.clone(),
        ),
        answer_agent(&core, &thread.id, DecisionKind::AllowOnce)
    );
    set.unwrap();
    // Declined, it isn't changed.
    let (set, _) = tokio::join!(
        setting("ui.theme", serde_json::json!("light"), me.clone()),
        answer_agent(&core, &thread.id, DecisionKind::Deny)
    );
    assert!(forbidden(set));
    assert_eq!(core.config().ui.theme, "dark");

    // A full-access agent could run anything anyway: no limits, and
    // nothing asked.
    set_mode(PermissionMode::FullAccess).await.unwrap();
    let quick = |f| tokio::time::timeout(Duration::from_secs(5), f);
    quick(setting(
        "harness.claude.path",
        serde_json::json!("/tmp/x"),
        me.clone(),
    ))
    .await
    .expect("asked a full-access agent")
    .unwrap();
    quick(automation(Some(PermissionMode::FullAccess)))
        .await
        .expect("asked a full-access agent")
        .unwrap();
    // The person in the app is not an agent.
    set_mode(PermissionMode::ReadOnly).await.unwrap();
    setting("browser.executable", serde_json::json!("/tmp/y"), None)
        .await
        .unwrap();
}

/// Answer the next thing an agent's own tools asked about in `thread`.
async fn answer_agent(core: &Arc<Core>, thread: &ThreadId, decision: DecisionKind) {
    wait_for(core, thread, |t, _| {
        t.status == ThreadStatus::WaitingApproval
    })
    .await;
    let (_, _, _, requests) = thread_snapshot(core, thread);
    let request = requests
        .iter()
        .find(|r| r.status == RequestStatus::Open)
        .unwrap();
    assert!(request.title.starts_with("Agentloft: "), "{request:?}");
    core.handle(Request::RespondRequest {
        thread_id: thread.clone(),
        request_id: request.id.clone(),
        decision,
        reply: None,
    })
    .await
    .unwrap();
}

/// Below full access an agent reads its own project's threads, the ones it
/// started or was started from, and the ones the person named to it with
/// `@`; never others because an agent's own text names them.
#[tokio::test]
async fn agents_read_only_threads_in_their_scope() {
    let dir = tempfile::tempdir().unwrap();
    let (here, there) = (dir.path().join("here"), dir.path().join("there"));
    std::fs::create_dir_all(&here).unwrap();
    std::fs::create_dir_all(&there).unwrap();
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(dir.path().join("config.toml")),
            flush_interval: Duration::from_millis(20),
            ..Default::default()
        },
    );
    let me = new_thread(&core, &here).await;
    core.handle(Request::SetPermissionMode {
        thread_id: me.id.clone(),
        mode: Some(PermissionMode::Auto),
    })
    .await
    .unwrap();
    let sibling = new_thread(&core, &here).await;
    let named = new_thread(&core, &there).await;
    let unnamed = new_thread(&core, &there).await;
    let mentioned_by_agent = new_thread(&core, &there).await;
    let reference = |t: &Thread| {
        format!(
            "{}T{}{}{}",
            loft_protocol::thread_ref::OPEN,
            loft_protocol::thread_ref::ID,
            t.id.as_str(),
            loft_protocol::thread_ref::CLOSE
        )
    };
    // The person names one thread over there…
    core.handle(Request::SendMessage {
        thread_id: me.id.clone(),
        text: format!("Compare with this:\n\n{}", reference(&named)),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &me.id, turn_done).await;
    // …and the agent's own answer names another, which grants nothing.
    let (_, _, items, _) = thread_snapshot(&core, &me.id);
    let mut forged = items.last().unwrap().clone();
    forged.id = ItemId::new();
    forged.body = ItemBody::AssistantMessage {
        text: reference(&mentioned_by_agent),
    };
    core.commit(vec![Event::ItemUpserted { item: forged }])
        .unwrap();
    // It starts one there itself.
    let Response::Thread { thread: child } = core
        .handle(Request::SpawnThread {
            from: me.id.clone(),
            prompt: "look".into(),
            title: None,
            harness: None,
            model: None,
            effort: None,
            permission_mode: None,
            worktree: false,
            top_level: false,
            project: Some(there.to_string_lossy().into_owned()),
            chat: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_ne!(child.project_id, me.project_id);

    let from = Some(me.id.clone());
    let read = |id: &ThreadId, from: Option<ThreadId>| {
        core.handle(Request::ReadThread {
            thread_id: id.clone(),
            detail: loft_protocol::ReadDetail::Summary,
            from,
        })
    };
    let listed = |from: Option<ThreadId>| async {
        let Response::Json { value } = core
            .handle(Request::ListThreads {
                query: None,
                project_id: None,
                from,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        value.to_string()
    };
    for t in [&me, &sibling, &named, &child] {
        read(&t.id, from.clone()).await.unwrap();
        assert!(listed(from.clone()).await.contains(t.id.as_str()));
    }
    for t in [&unnamed, &mentioned_by_agent] {
        let err = read(&t.id, from.clone()).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        assert!(!listed(from.clone()).await.contains(t.id.as_str()));
        for request in [
            Request::GetDiff {
                thread_id: t.id.clone(),
                scope: loft_protocol::DiffScope::Thread,
                from: from.clone(),
            },
            Request::ThreadOutcome {
                thread_id: t.id.clone(),
                from: from.clone(),
            },
        ] {
            assert!(core.handle(request).await.is_err());
        }
        // The person's app reads anything.
        read(&t.id, None).await.unwrap();
    }
    // The child sees its parent too.
    read(&me.id, Some(child.id.clone())).await.unwrap();

    // Full access: everything.
    core.handle(Request::SetPermissionMode {
        thread_id: me.id.clone(),
        mode: Some(PermissionMode::FullAccess),
    })
    .await
    .unwrap();
    read(&unnamed.id, from.clone()).await.unwrap();
    assert!(listed(from.clone()).await.contains(unnamed.id.as_str()));
}

/// What an agent asks to do through Agentloft's tools waits for the
/// person's answer; a turn that ends first counts as no.
#[tokio::test]
async fn an_agents_ask_waits_for_the_person() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let ask = || {
        f.core.handle(Request::AgentApproval {
            thread_id: thread.id.clone(),
            title: "remove the project “x”".into(),
            reason: "because".into(),
        })
    };
    let (allowed, _) = tokio::join!(
        ask(),
        answer_agent(&f.core, &thread.id, DecisionKind::AllowOnce)
    );
    allowed.unwrap();
    let (denied, _) = tokio::join!(ask(), answer_agent(&f.core, &thread.id, DecisionKind::Deny));
    assert_eq!(denied.unwrap_err().code, ErrorCode::Forbidden);
    let (_, _, _, requests) = thread_snapshot(&f.core, &thread.id);
    assert!(requests.iter().all(|r| r.status == RequestStatus::Resolved));
    assert_eq!(
        thread_snapshot(&f.core, &thread.id).0.status,
        ThreadStatus::Idle
    );

    // Asked during a turn that is then stopped: no.
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "slow a b c d e f g h".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    let stop = async {
        wait_for(&f.core, &thread.id, |t, _| {
            t.status == ThreadStatus::WaitingApproval
        })
        .await;
        f.core
            .handle(Request::Interrupt {
                thread_id: thread.id.clone(),
            })
            .await
            .unwrap();
    };
    let (stopped, _) = tokio::join!(ask(), stop);
    assert_eq!(stopped.unwrap_err().code, ErrorCode::Forbidden);
}

/// Out-of-band secret delivery: prompts even in FullAccess, writes directly to
/// disk, never leaks the secret into tool responses, event broadcasts, thread
/// snapshots, transcripts, or the SQLite database file.
#[tokio::test]
async fn a_secret_request_delivers_out_of_band_without_leaking() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    // Even FullAccess must still prompt the user for a secret.
    f.core
        .handle(Request::SetPermissionMode {
            thread_id: thread.id.clone(),
            mode: Some(PermissionMode::FullAccess),
        })
        .await
        .unwrap();

    let mut bus = f.core.subscribe();
    let canary = "s3cr3t-canary-99887766";

    // 1. Ephemeral file delivery + delete_secret.
    let ask_ephemeral = f.core.handle(Request::RequestSecret {
        thread_id: thread.id.clone(),
        label: "Staging DB password".into(),
        reason: "Run schema migration".into(),
        target: loft_protocol::SecretTarget::EphemeralFile { ttl_seconds: 120 },
    });
    let submit_ephemeral = async {
        wait_for(&f.core, &thread.id, |t, _| {
            t.status == ThreadStatus::WaitingApproval
        })
        .await;
        let (_, _, _, reqs) = thread_snapshot(&f.core, &thread.id);
        let open = reqs
            .into_iter()
            .find(|r| r.status == RequestStatus::Open)
            .expect("open secret request");
        assert_eq!(open.kind, loft_protocol::RequestKind::Secret);
        let prompt = open.secret_prompt().expect("secret prompt detail");
        assert_eq!(prompt.label, "Staging DB password");
        assert_eq!(prompt.reason, "Run schema migration");

        // RespondRequest AllowOnce is refused for secret prompts.
        let bad = f
            .core
            .handle(Request::RespondRequest {
                thread_id: thread.id.clone(),
                request_id: open.id.clone(),
                decision: DecisionKind::AllowOnce,
                reply: None,
            })
            .await;
        assert_eq!(bad.unwrap_err().code, ErrorCode::BadRequest);

        f.core
            .handle(Request::SubmitSecret {
                thread_id: thread.id.clone(),
                request_id: open.id,
                value: Some(loft_protocol::SecretString::new(canary)),
            })
            .await
            .unwrap();
    };
    let (resp, _) = tokio::join!(ask_ephemeral, submit_ephemeral);
    let Response::Json { value } = resp.unwrap() else {
        panic!("expected Json metadata");
    };
    assert_eq!(value["status"], "provided");
    assert_eq!(value["target"]["kind"], "ephemeral_file");
    assert!(!value.to_string().contains(canary));
    let secret_path = value["target"]["path"].as_str().unwrap().to_owned();
    assert_eq!(std::fs::read_to_string(&secret_path).unwrap(), canary);

    f.core
        .handle(Request::DeleteSecret {
            path: secret_path.clone(),
        })
        .await
        .unwrap();
    assert!(!std::path::Path::new(&secret_path).exists());

    // 2. Env file delivery.
    let ask_env = f.core.handle(Request::RequestSecret {
        thread_id: thread.id.clone(),
        label: "API key".into(),
        reason: "Configure local env".into(),
        target: loft_protocol::SecretTarget::EnvFile {
            path: ".env.local".into(),
            env_key: "MY_API_KEY".into(),
        },
    });
    let submit_env = async {
        wait_for(&f.core, &thread.id, |t, _| {
            t.status == ThreadStatus::WaitingApproval
        })
        .await;
        let (_, _, _, reqs) = thread_snapshot(&f.core, &thread.id);
        let open = reqs
            .into_iter()
            .find(|r| r.status == RequestStatus::Open)
            .expect("open env secret request");
        let prompt = open.secret_prompt().unwrap();
        assert!(prompt.resolved_path.ends_with(".env.local"));
        f.core
            .handle(Request::SubmitSecret {
                thread_id: thread.id.clone(),
                request_id: open.id,
                value: Some(loft_protocol::SecretString::new(canary)),
            })
            .await
            .unwrap();
    };
    let (env_resp, _) = tokio::join!(ask_env, submit_env);
    let Response::Json { value: env_meta } = env_resp.unwrap() else {
        panic!("expected Json");
    };
    assert_eq!(env_meta["target"]["env_key"], "MY_API_KEY");
    assert!(!env_meta.to_string().contains(canary));
    let env_contents = std::fs::read_to_string(f._dir.path().join(".env.local")).unwrap();
    assert!(env_contents.contains(&format!("MY_API_KEY={canary}")));

    // 3. Cancel returns Forbidden and writes nothing.
    let cancel_file = f._dir.path().join("never-written.txt");
    let ask_cancel = f.core.handle(Request::RequestSecret {
        thread_id: thread.id.clone(),
        label: "Token".into(),
        reason: "Test cancel".into(),
        target: loft_protocol::SecretTarget::File {
            path: "never-written.txt".into(),
            append_newline: false,
        },
    });
    let do_cancel = async {
        wait_for(&f.core, &thread.id, |t, _| {
            t.status == ThreadStatus::WaitingApproval
        })
        .await;
        let (_, _, _, reqs) = thread_snapshot(&f.core, &thread.id);
        let open = reqs
            .into_iter()
            .find(|r| r.status == RequestStatus::Open)
            .unwrap();
        f.core
            .handle(Request::SubmitSecret {
                thread_id: thread.id.clone(),
                request_id: open.id,
                value: None,
            })
            .await
            .unwrap();
    };
    let (canceled, _) = tokio::join!(ask_cancel, do_cancel);
    assert_eq!(canceled.unwrap_err().code, ErrorCode::Forbidden);
    assert!(!cancel_file.exists());

    // 4. Zero-leak audit: check events, snapshot, transcript, and raw SQLite DB.
    while let Ok(msg) = bus.try_recv() {
        if let BusMsg::Event(env) = msg {
            let serialized = serde_json::to_string(&env).unwrap();
            assert!(!serialized.contains(canary), "leaked in event bus");
        }
    }
    let (t, turns, items, reqs) = thread_snapshot(&f.core, &thread.id);
    assert!(
        !serde_json::to_string(&(&t, &turns, &items, &reqs))
            .unwrap()
            .contains(canary)
    );
    let Response::Text { text: transcript } = f
        .core
        .handle(Request::ReadThread {
            thread_id: thread.id.clone(),
            detail: loft_protocol::ReadDetail::Full,
            from: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected Text");
    };
    assert!(!transcript.contains(canary));
    let db_bytes = std::fs::read(&f.db).unwrap();
    assert!(
        !db_bytes
            .windows(canary.len())
            .any(|w| w == canary.as_bytes()),
        "secret leaked into SQLite database!"
    );

    // 5. Startup recovery sweeps leftover ephemeral secret files.
    let stale = f._dir.path().join("secrets/secret-stale-test");
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, "old-secret").unwrap();
    f.core.recover().unwrap();
    assert!(!stale.exists());
}

/// An icon is copied into Agentloft's home, where browser sessions can read
/// it: only an image is, whatever another file is called.
#[tokio::test]
async fn only_images_become_project_icons() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(home.join("config.toml")),
            ..Default::default()
        },
    );
    let project = new_thread(&core, &work).await.project_id;
    let set = |path: &std::path::Path| {
        core.handle(Request::SetProjectIcon {
            project_id: project.clone(),
            icon: Some(path.to_string_lossy().into_owned()),
        })
    };
    let key = dir.path().join("id_ed25519");
    std::fs::write(&key, "-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();
    assert!(set(&key).await.is_err(), "no extension: was copied as .png");
    let named = dir.path().join("key.png");
    std::fs::copy(&key, &named).unwrap();
    assert!(set(&named).await.is_err());
    // Not in the icons folder just by naming it in the path.
    std::fs::create_dir_all(home.join("icons")).unwrap();
    assert!(set(&home.join("icons/../../key.png")).await.is_err());
    assert!(!home.join("icons").read_dir().unwrap().any(|_| true));

    let png = dir.path().join("logo.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
    let Response::Project { project } = set(&png).await.unwrap() else {
        panic!()
    };
    assert!(
        project
            .icon
            .unwrap()
            .starts_with(&*home.join("icons").to_string_lossy())
    );
}

/// An agent's browser opens local pages from its workspace unless its
/// thread has full access.
#[tokio::test]
async fn only_full_access_opens_any_local_file() {
    let f = fixture();
    let thread = new_thread(&f.core, f._dir.path()).await;
    let options = f.core.drive_options(Some(&thread));
    assert!(!options.any_local_file);
    assert!(
        options
            .file_roots
            .contains(&std::path::PathBuf::from(&thread.cwd))
    );
    f.core
        .handle(Request::SetPermissionMode {
            thread_id: thread.id.clone(),
            mode: Some(PermissionMode::FullAccess),
        })
        .await
        .unwrap();
    let thread = f
        .core
        .with_store(|s| s.thread(&thread.id))
        .unwrap()
        .unwrap();
    assert!(f.core.drive_options(Some(&thread)).any_local_file);
}

// Lines recorded from agy 1.6.4.
#[test]
fn an_antigravity_answer_names_the_conversation_to_remove() {
    let id = "f3d4877b-f738-4dd9-937b-fe3b580a1a16";
    let init = format!(r#"{{"event":"init","conversation_id":"{id}","init":{{}}}}"#);
    let done = r#"{"event":"result","result":{"status":"SUCCESS","response":"pineapple\n"}}"#;
    let (conversation, answer) = crate::antigravity_answer(&format!("{init}\n{done}\n"));
    assert_eq!(conversation.as_deref(), Some(id));
    assert_eq!(answer.unwrap(), "pineapple\n");

    let failed = r#"{"event":"result","result":{"status":"ERROR","response":"","error":"quota"}}"#;
    let (conversation, answer) = crate::antigravity_answer(&format!("{init}\n{failed}\n"));
    assert_eq!(conversation.as_deref(), Some(id));
    assert_eq!(answer.unwrap_err().to_string(), "quota");

    // Only an id is ever handed to the command that deletes.
    let odd = r#"{"event":"init","conversation_id":"--older-than=0s"}"#;
    let (conversation, answer) = crate::antigravity_answer(odd);
    assert_eq!(conversation, None);
    assert!(answer.is_err());
}

// One-off answers (titles, suggestions) carry the user's conversation, and
// every account can read a process's arguments (`/proc/<pid>/cmdline`,
// `ps`): each agent CLI gets the prompt on stdin. Its stand-ins are shell
// scripts.
#[cfg(unix)]
#[tokio::test]
async fn one_off_prompts_go_on_stdin_never_the_command_line() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    std::fs::create_dir_all(&log).unwrap();
    let names = ["claude", "codex", "opencode", "antigravity"];
    let mut config = String::new();
    for name in names {
        let script = dir.path().join(name);
        let answer = format!("answer from {name}");
        let answer = match name {
            "antigravity" => serde_json::json!({
                "event": "result", "result": { "status": "SUCCESS", "response": answer }
            })
            .to_string(),
            _ => answer,
        };
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" > '{log}/{name}.argv'\n\
                 /bin/cat > '{log}/{name}.stdin'\n\
                 printf '%s' '{answer}'\n",
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        config += &format!("[harness.{name}]\npath = \"{}\"\n", script.display());
    }
    let config_file = dir.path().join("config.toml");
    std::fs::write(&config_file, config).unwrap();
    // An empty PATH: never this computer's real agent CLIs.
    let empty = dir.path().join("empty-bin");
    std::fs::create_dir_all(&empty).unwrap();
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(config_file),
            env: Arc::new([("PATH".to_owned(), empty.display().to_string())].into()),
            ..Default::default()
        },
    );
    core.handle(Request::ReloadConfig).await.unwrap();
    assert!(
        core.config()
            .harness
            .opencode
            .path
            .starts_with(&*dir.path().to_string_lossy())
    );
    let prompt = "Title this: my secret plan, 'quoted' and -dashed\nsecond line";
    for name in names {
        let Response::Text { text } = core
            .handle(Request::AskOnce {
                prompt: prompt.to_owned(),
                harness: Some(HarnessId(name.into())),
                model: Some("m1".into()),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(text, format!("answer from {name}"));
        let argv = std::fs::read_to_string(log.join(format!("{name}.argv"))).unwrap();
        assert!(
            !argv.contains("secret"),
            "{name} got the prompt as an argument: {argv}"
        );
        assert!(argv.contains("m1"), "{name}: {argv}");
        let stdin = std::fs::read_to_string(log.join(format!("{name}.stdin"))).unwrap();
        let given = match name {
            "antigravity" => {
                let v: serde_json::Value = serde_json::from_str(&stdin).unwrap();
                v["message"]["content"].as_str().unwrap().to_owned()
            }
            _ => stdin,
        };
        assert_eq!(given, prompt, "{name}'s stdin");
    }
}

#[tokio::test]
async fn plan_limits_caches_until_refreshed() {
    use std::sync::atomic::{AtomicU32, Ordering};

    struct CountingHarness {
        calls: Arc<AtomicU32>,
    }

    impl Harness for CountingHarness {
        fn id(&self) -> HarnessId {
            HarnessId("counting".into())
        }
        fn capabilities(&self) -> loft_harness::Capabilities {
            Default::default()
        }
        fn open_session(
            &self,
            _cfg: loft_harness::SessionConfig,
        ) -> anyhow::Result<loft_harness::SessionHandle> {
            anyhow::bail!("unused")
        }
        fn plan_limits(
            &self,
            _env: &HashMap<String, String>,
            _binary: Option<PathBuf>,
        ) -> anyhow::Result<Option<serde_json::Value>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Some(serde_json::json!({ "call": n })))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![
            Arc::new(FakeHarness),
            Arc::new(CountingHarness {
                calls: calls.clone(),
            }),
        ],
        CoreOptions::default(),
    );
    let ask = |refresh| Request::PlanLimits {
        harness: HarnessId("counting".into()),
        refresh,
    };
    let Response::AgentInfo { info: first } = core.handle(ask(false)).await.unwrap() else {
        panic!()
    };
    let Response::AgentInfo { info: second } = core.handle(ask(false)).await.unwrap() else {
        panic!()
    };
    let Response::AgentInfo { info: third } = core.handle(ask(true)).await.unwrap() else {
        panic!()
    };
    assert_eq!(first["call"], 1);
    assert_eq!(second["call"], 1, "cached answer reused");
    assert_eq!(third["call"], 2, "refresh bypasses cache");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // Harnesses without plan limits return Unsupported.
    let err = core
        .handle(Request::PlanLimits {
            harness: HarnessId(HarnessId::FAKE.into()),
            refresh: false,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
}

#[tokio::test]
async fn list_models_caches_until_refreshed() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    struct CountingModelsHarness {
        calls: Arc<AtomicU32>,
        fail_next: Arc<AtomicBool>,
    }

    impl Harness for CountingModelsHarness {
        fn id(&self) -> HarnessId {
            HarnessId("counting-models".into())
        }
        fn capabilities(&self) -> loft_harness::Capabilities {
            Default::default()
        }
        fn open_session(
            &self,
            _cfg: loft_harness::SessionConfig,
        ) -> anyhow::Result<loft_harness::SessionHandle> {
            anyhow::bail!("unused")
        }
        fn list_models(
            &self,
            _env: &HashMap<String, String>,
            _binary: Option<PathBuf>,
        ) -> anyhow::Result<Vec<loft_protocol::ModelInfo>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_next.swap(false, Ordering::SeqCst) {
                anyhow::bail!("cli unreachable");
            }
            Ok(vec![loft_protocol::ModelInfo {
                id: format!("model-v{n}"),
                display_name: format!("Model v{n}"),
                is_default: true,
                ..Default::default()
            }])
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    let fail_next = Arc::new(AtomicBool::new(false));
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![
            Arc::new(FakeHarness),
            Arc::new(CountingModelsHarness {
                calls: calls.clone(),
                fail_next: fail_next.clone(),
            }),
        ],
        CoreOptions::default(),
    );
    let ask = |refresh| Request::ListModels {
        harness: HarnessId("counting-models".into()),
        refresh,
    };

    let Response::Models { models: first } = core.handle(ask(false)).await.unwrap() else {
        panic!()
    };
    let Response::Models { models: second } = core.handle(ask(false)).await.unwrap() else {
        panic!()
    };
    assert_eq!(first[0].id, "model-v1");
    assert_eq!(second[0].id, "model-v1", "cached models reused");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Explicit refresh bypasses the cache and updates it for later callers.
    let Response::Models { models: third } = core.handle(ask(true)).await.unwrap() else {
        panic!()
    };
    let Response::Models { models: fourth } = core.handle(ask(false)).await.unwrap() else {
        panic!()
    };
    assert_eq!(third[0].id, "model-v2", "refresh picks up new models");
    assert_eq!(
        fourth[0].id, "model-v2",
        "cache updated with refreshed models"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // A failing explicit refresh reports the error and keeps the cached list.
    fail_next.store(true, Ordering::SeqCst);
    let err = core.handle(ask(true)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Harness);
    let Response::Models { models: fifth } = core.handle(ask(false)).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        fifth[0].id, "model-v2",
        "cached models survive a failed refresh"
    );
}

/// A non-subagent background tool (such as Antigravity's backgrounded
/// `run_command`) stays `InProgress` past `TurnCompleted` while `waiting_on`
/// names it, receives its real result when it finishes, and an unsolicited
/// followup turn runs and completes cleanly.
#[tokio::test]
async fn a_background_tool_outlives_its_turn_and_wakes_an_autonomous_turn() {
    use loft_harness::{HarnessEvent, SessionCommand, SessionHandle, ToolResult};
    use tokio::sync::Mutex;

    struct BgToolHarness {
        events: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<HarnessEvent>>>>,
    }

    impl Harness for BgToolHarness {
        fn id(&self) -> HarnessId {
            HarnessId("bgtool".into())
        }
        fn capabilities(&self) -> loft_harness::Capabilities {
            Default::default()
        }
        fn open_session(&self, _cfg: loft_harness::SessionConfig) -> anyhow::Result<SessionHandle> {
            let (handle, mut ends) = SessionHandle::pair();
            let slot = self.events.clone();
            tokio::spawn(async move {
                *slot.lock().await = Some(ends.events.clone());
                while let Some(cmd) = ends.commands.recv().await {
                    match cmd {
                        SessionCommand::StartTurn(_) => {
                            let _ = ends.events.send(HarnessEvent::TurnStarted);
                            let _ = ends.events.send(HarnessEvent::ItemStarted {
                                native_id: "bg1".into(),
                                body: ItemBody::ToolCall {
                                    tool: "Shell".into(),
                                    tool_kind: loft_protocol::ToolKind::Command,
                                    title: "sleep 4 && echo BG_DONE".into(),
                                    input: serde_json::json!({ "command": "sleep 4 && echo BG_DONE" }),
                                    output: None,
                                    is_error: false,
                                    images: Vec::new(),
                                },
                                parent: None,
                            });
                            let _ = ends.events.send(HarnessEvent::BackgroundTasks(vec![
                                "sleep 4 && echo BG_DONE".into(),
                            ]));
                            let _ = ends.events.send(HarnessEvent::TurnCompleted {
                                status: TurnStatus::Completed,
                                usage: None,
                                error: None,
                            });
                        }
                        SessionCommand::Shutdown => break,
                        _ => {}
                    }
                }
            });
            Ok(handle)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let tx_slot: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<HarnessEvent>>>> =
        Arc::new(Mutex::new(None));
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(BgToolHarness {
            events: tx_slot.clone(),
        })],
        CoreOptions::default(),
    );
    let Response::Project { project } = core
        .handle(Request::AddProject {
            path: dir.path().to_string_lossy().into_owned(),
            name: Some("p".into()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Response::Thread { thread } = core
        .handle(Request::CreateThread {
            project_id: project.id,
            harness: HarnessId("bgtool".into()),
            title: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "run bg".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;

    let (thread_now, turns, items, _) = thread_snapshot(&core, &thread.id);
    assert_eq!(turns.len(), 1);
    assert!(thread_now.is_waiting());
    assert_eq!(thread_now.waiting_on, vec!["sleep 4 && echo BG_DONE"]);
    let tool = items
        .iter()
        .find(|i| matches!(&i.body, ItemBody::ToolCall { title, .. } if title == "sleep 4 && echo BG_DONE"))
        .expect("background tool item");
    assert_eq!(tool.status, ItemStatus::InProgress);

    // Background tool finishes, then an unsolicited turn runs and finishes.
    let tx = tx_slot.lock().await.clone().unwrap();
    tx.send(HarnessEvent::ItemCompleted {
        native_id: "bg1".into(),
        body: None,
        tool_result: Some(ToolResult {
            output: "BG_DONE".into(),
            is_error: false,
            images: Vec::new(),
        }),
        status: ItemStatus::Completed,
    })
    .unwrap();
    tx.send(HarnessEvent::BackgroundTasks(vec![])).unwrap();
    wait_for(&core, &thread.id, |t, _| t.waiting_on.is_empty()).await;

    let (_, _, items, _) = thread_snapshot(&core, &thread.id);
    let tool = items.iter().find(|i| i.id == tool.id).unwrap();
    assert_eq!(tool.status, ItemStatus::Completed);
    assert!(matches!(
        &tool.body,
        ItemBody::ToolCall { output: Some(o), .. } if o == "BG_DONE"
    ));

    tx.send(HarnessEvent::TurnStarted).unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        t.status == ThreadStatus::Running && turns.len() == 2
    })
    .await;
    tx.send(HarnessEvent::ItemStarted {
        native_id: "m2".into(),
        body: ItemBody::AssistantMessage {
            text: "BG finished!".into(),
        },
        parent: None,
    })
    .unwrap();
    tx.send(HarnessEvent::ItemCompleted {
        native_id: "m2".into(),
        body: None,
        tool_result: None,
        status: ItemStatus::Completed,
    })
    .unwrap();
    tx.send(HarnessEvent::TurnCompleted {
        status: TurnStatus::Completed,
        usage: None,
        error: None,
    })
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 2 && turn_done(t, turns)
    })
    .await;
}

#[tokio::test]
async fn cross_harness_handoff_full_then_delta_and_cancel_switch() {
    use loft_harness::{
        Capabilities, HandoffContext, Harness, HarnessEvent, SessionCommand, SessionConfig,
        SessionHandle,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Clone)]
    struct RecordedTurn {
        resume: Option<String>,
        text: String,
        handoff: Option<HandoffContext>,
    }

    struct RecordingHarness {
        id: &'static str,
        model: &'static str,
        inject: bool,
        opens: Arc<AtomicUsize>,
        turns: Arc<std::sync::Mutex<Vec<RecordedTurn>>>,
    }

    impl Harness for RecordingHarness {
        fn id(&self) -> HarnessId {
            HarnessId(self.id.into())
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities {
                inject_history: self.inject,
                ..Default::default()
            }
        }

        fn open_session(&self, cfg: SessionConfig) -> anyhow::Result<SessionHandle> {
            let open_no = self.opens.fetch_add(1, Ordering::SeqCst) + 1;
            let (handle, mut ends) = SessionHandle::pair();
            let id = self.id;
            let model = self.model;
            let inject = self.inject;
            let resume = cfg.resume.clone();
            let session_id = resume
                .clone()
                .unwrap_or_else(|| format!("{id}-session-{open_no}"));
            let turns = self.turns.clone();
            tokio::spawn(async move {
                ends.emit(HarnessEvent::SessionReady {
                    native_session_id: session_id,
                    model: Some(model.into()),
                    slash_commands: vec![],
                    models: vec![],
                });
                let mut turn_no = 0u32;
                while let Some(cmd) = ends.commands.recv().await {
                    match cmd {
                        SessionCommand::StartTurn(input) => {
                            turn_no += 1;
                            let had_handoff = input.handoff.is_some();
                            turns.lock().unwrap().push(RecordedTurn {
                                resume: resume.clone(),
                                text: input.text.clone(),
                                handoff: input.handoff.clone(),
                            });
                            ends.emit(HarnessEvent::TurnStarted);
                            if had_handoff && inject {
                                ends.emit(HarnessEvent::HandoffDelivered { injected: true });
                            }
                            let nid = format!("{id}-m-{turn_no}");
                            ends.emit(HarnessEvent::ItemStarted {
                                native_id: nid.clone(),
                                body: ItemBody::AssistantMessage {
                                    text: String::new(),
                                },
                                parent: None,
                            });
                            ends.emit(HarnessEvent::ItemCompleted {
                                native_id: nid,
                                body: Some(ItemBody::AssistantMessage {
                                    text: format!("{id} reply: {}", input.text),
                                }),
                                tool_result: None,
                                status: ItemStatus::Completed,
                            });
                            ends.emit(HarnessEvent::TurnCompleted {
                                status: TurnStatus::Completed,
                                usage: None,
                                error: None,
                            });
                        }
                        SessionCommand::Shutdown => break,
                        _ => {}
                    }
                }
            });
            Ok(handle)
        }
    }

    let alpha_opens = Arc::new(AtomicUsize::new(0));
    let alpha_turns = Arc::new(std::sync::Mutex::new(Vec::new()));
    let beta_opens = Arc::new(AtomicUsize::new(0));
    let beta_turns = Arc::new(std::sync::Mutex::new(Vec::new()));
    let core = Core::new(
        Store::open_in_memory().unwrap(),
        vec![
            Arc::new(RecordingHarness {
                id: "alpha",
                model: "alpha-1",
                inject: false,
                opens: alpha_opens.clone(),
                turns: alpha_turns.clone(),
            }),
            Arc::new(RecordingHarness {
                id: "beta",
                model: "beta-1",
                inject: true,
                opens: beta_opens.clone(),
                turns: beta_turns.clone(),
            }),
        ],
        CoreOptions {
            flush_interval: Duration::from_millis(20),
            ..Default::default()
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let Response::Project { project } = core
        .handle(Request::AddProject {
            path: dir.path().to_string_lossy().into_owned(),
            name: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Response::Thread { thread } = core
        .handle(Request::CreateThread {
            project_id: project.id,
            harness: HarnessId("alpha".into()),
            title: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };

    // Turn 1 on alpha.
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Implement feature X".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;
    assert_eq!(alpha_opens.load(Ordering::SeqCst), 1);

    // Browse to beta and immediately switch back to alpha before sending:
    // no handoff and no session restart.
    core.handle(Request::SetThreadHarness {
        thread_id: thread.id.clone(),
        harness: HarnessId("beta".into()),
        model: None,
        effort: None,
    })
    .await
    .unwrap();
    core.handle(Request::SetThreadHarness {
        thread_id: thread.id.clone(),
        harness: HarnessId("alpha".into()),
        model: None,
        effort: None,
    })
    .await
    .unwrap();
    assert_eq!(beta_opens.load(Ordering::SeqCst), 0);
    let (_, _, items, _) = thread_snapshot(&core, &thread.id);
    assert!(
        !items
            .iter()
            .any(|i| matches!(i.body, ItemBody::Handoff { .. }))
    );

    // Switch to beta and send Turn 2 -> Full handoff, native injection.
    core.handle(Request::SetThreadHarness {
        thread_id: thread.id.clone(),
        harness: HarnessId("beta".into()),
        model: None,
        effort: None,
    })
    .await
    .unwrap();
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Add unit tests".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 2 && turn_done(t, turns)
    })
    .await;

    {
        let recorded = beta_turns.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].resume, None);
        assert_eq!(recorded[0].text, "Add unit tests");
        let h = recorded[0].handoff.as_ref().expect("full handoff");
        assert!(h.header.contains("full conversation"), "{}", h.header);
        assert!(h.inline.contains("Implement feature X"), "{}", h.inline);
        assert!(h.inline.contains("alpha reply: Implement feature X"));
        assert!(h.full_fallback.is_none());
    }
    let (_, turns, items, _) = thread_snapshot(&core, &thread.id);
    assert_eq!(turns[0].harness, Some(HarnessId("alpha".into())));
    assert_eq!(turns[1].harness, Some(HarnessId("beta".into())));
    let handoff_pos = items
        .iter()
        .position(|i| matches!(i.body, ItemBody::Handoff { .. }))
        .expect("handoff item");
    let user2_pos = items
        .iter()
        .position(
            |i| matches!(&i.body, ItemBody::UserMessage { text, .. } if text == "Add unit tests"),
        )
        .expect("user2 item");
    assert!(handoff_pos < user2_pos, "handoff precedes user bubble");
    let ItemBody::Handoff {
        from_harness,
        to_harness,
        strategy,
        selected_items,
        omitted_items,
        delivery,
        ..
    } = &items[handoff_pos].body
    else {
        panic!()
    };
    assert_eq!(from_harness.as_str(), "alpha");
    assert_eq!(to_harness.as_str(), "beta");
    assert_eq!(*strategy, loft_protocol::HandoffStrategy::Full);
    assert_eq!(*selected_items, 2);
    assert_eq!(*omitted_items, 0);
    assert_eq!(*delivery, Some(loft_protocol::HandoffDelivery::Injected));
    assert_eq!(items[handoff_pos].status, ItemStatus::Completed);

    // Switch BACK to alpha and send Turn 3 -> resumes alpha-session-1 with Delta handoff!
    core.handle(Request::SetThreadHarness {
        thread_id: thread.id.clone(),
        harness: HarnessId("alpha".into()),
        model: None,
        effort: None,
    })
    .await
    .unwrap();
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Update docs".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 3 && turn_done(t, turns)
    })
    .await;

    {
        let recorded = alpha_turns.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1].resume.as_deref(), Some("alpha-session-1"));
        let h = recorded[1].handoff.as_ref().expect("delta handoff");
        assert!(
            h.header.contains("delta since your last turn"),
            "{}",
            h.header
        );
        assert!(h.inline.contains("Add unit tests"), "{}", h.inline);
        assert!(h.inline.contains("beta reply: Add unit tests"));
        assert!(
            !h.inline.contains("Implement feature X"),
            "delta should not repeat Turn 1: {}",
            h.inline
        );
        let fallback = h.full_fallback.as_ref().expect("full fallback for delta");
        assert!(fallback.inline.contains("Implement feature X"));
        assert!(fallback.inline.contains("Add unit tests"));
    }
    let (_, _, items, _) = thread_snapshot(&core, &thread.id);
    let handoffs: Vec<_> = items
        .iter()
        .filter(|i| matches!(i.body, ItemBody::Handoff { .. }))
        .collect();
    assert_eq!(handoffs.len(), 2);
    assert!(matches!(
        &handoffs[1].body,
        ItemBody::Handoff {
            from_harness,
            to_harness,
            strategy: loft_protocol::HandoffStrategy::Delta,
            delivery: Some(loft_protocol::HandoffDelivery::Inline),
            ..
        } if from_harness.as_str() == "beta" && to_harness.as_str() == "alpha"
    ));
}

#[tokio::test]
async fn cross_harness_handoff_slash_defer_clear_boundary_and_retry_after_failure() {
    use loft_harness::{
        Capabilities, HandoffContext, Harness, HarnessEvent, SessionCommand, SessionConfig,
        SessionHandle,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    type SeenTurns = Arc<std::sync::Mutex<Vec<(Option<String>, String, Option<HandoffContext>)>>>;

    struct FlakyHarness {
        id: &'static str,
        fail_next: Arc<AtomicBool>,
        seen: SeenTurns,
    }

    impl Harness for FlakyHarness {
        fn id(&self) -> HarnessId {
            HarnessId(self.id.into())
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }

        fn open_session(&self, cfg: SessionConfig) -> anyhow::Result<SessionHandle> {
            let (handle, mut ends) = SessionHandle::pair();
            let id = self.id;
            let resume = cfg.resume.clone();
            let fail_next = self.fail_next.clone();
            let seen = self.seen.clone();
            let session_id = resume
                .clone()
                .unwrap_or_else(|| format!("{id}-{}", uuid::Uuid::new_v4()));
            tokio::spawn(async move {
                ends.emit(HarnessEvent::SessionReady {
                    native_session_id: session_id,
                    model: Some(format!("{id}-m")),
                    slash_commands: vec![],
                    models: vec![],
                });
                let mut n = 0u32;
                while let Some(cmd) = ends.commands.recv().await {
                    match cmd {
                        SessionCommand::StartTurn(input) => {
                            n += 1;
                            seen.lock().unwrap().push((
                                resume.clone(),
                                input.text.clone(),
                                input.handoff.clone(),
                            ));
                            if fail_next.swap(false, Ordering::SeqCst) {
                                ends.emit(HarnessEvent::TurnCompleted {
                                    status: TurnStatus::Failed,
                                    usage: None,
                                    error: Some("auth required".into()),
                                });
                                continue;
                            }
                            ends.emit(HarnessEvent::TurnStarted);
                            let nid = format!("{id}-{n}");
                            ends.emit(HarnessEvent::ItemStarted {
                                native_id: nid.clone(),
                                body: ItemBody::AssistantMessage {
                                    text: String::new(),
                                },
                                parent: None,
                            });
                            ends.emit(HarnessEvent::ItemCompleted {
                                native_id: nid,
                                body: Some(ItemBody::AssistantMessage {
                                    text: format!("{id}: {}", input.text),
                                }),
                                tool_result: None,
                                status: ItemStatus::Completed,
                            });
                            ends.emit(HarnessEvent::TurnCompleted {
                                status: TurnStatus::Completed,
                                usage: None,
                                error: None,
                            });
                        }
                        SessionCommand::Shutdown => break,
                        _ => {}
                    }
                }
            });
            Ok(handle)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let a_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let b_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let b_fail = Arc::new(AtomicBool::new(true));

    let make_core = |a_seen: Arc<_>, b_seen: Arc<_>, b_fail: Arc<_>| {
        Core::new(
            Store::open(&db).unwrap(),
            vec![
                Arc::new(FlakyHarness {
                    id: "a",
                    fail_next: Arc::new(AtomicBool::new(false)),
                    seen: a_seen,
                }),
                Arc::new(FlakyHarness {
                    id: "b",
                    fail_next: b_fail,
                    seen: b_seen,
                }),
            ],
            CoreOptions {
                flush_interval: Duration::from_millis(20),
                ..Default::default()
            },
        )
    };

    let core = make_core(a_seen.clone(), b_seen.clone(), b_fail.clone());
    let Response::Project { project } = core
        .handle(Request::AddProject {
            path: dir.path().to_string_lossy().into_owned(),
            name: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Response::Thread { thread } = core
        .handle(Request::CreateThread {
            project_id: project.id,
            harness: HarnessId("a".into()),
            title: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };

    // Turn 1 on `a`.
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Old secret context".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, turn_done).await;

    // Switch to `b`, send `/status` -> slash command defers handoff.
    core.handle(Request::SetThreadHarness {
        thread_id: thread.id.clone(),
        harness: HarnessId("b".into()),
        model: None,
        effort: None,
    })
    .await
    .unwrap();
    // Temporarily don't fail `/status`.
    b_fail.store(false, Ordering::SeqCst);
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "/status".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 2 && turn_done(t, turns)
    })
    .await;
    assert!(
        b_seen.lock().unwrap()[0].2.is_none(),
        "slash defers handoff"
    );

    // Next normal message fails on `b` -> handoff marked Failed, not lost.
    b_fail.store(true, Ordering::SeqCst);
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Continue".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 3 && turn_done(t, turns)
    })
    .await;
    let (_, turns, items, _) = thread_snapshot(&core, &thread.id);
    assert_eq!(turns[2].status, TurnStatus::Failed);
    let failed_h = items
        .iter()
        .find(|i| matches!(i.body, ItemBody::Handoff { .. }))
        .expect("failed handoff row");
    assert_eq!(failed_h.status, ItemStatus::Failed);

    // Restart daemon and retry on `b` -> handoff still delivers!
    core.shutdown().await;
    let core = make_core(a_seen.clone(), b_seen.clone(), b_fail.clone());
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Continue".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 4 && turn_done(t, turns)
    })
    .await;
    let last_b = b_seen.lock().unwrap().last().cloned().unwrap();
    let delivered = last_b.2.expect("handoff retried after restart");
    assert!(delivered.inline.contains("Old secret context"));

    // `/clear` on `b`, then fresh topic on `b`, then switch back to `a`:
    // `a` must start a fresh session (no resume of pre-clear session) and
    // only receive post-clear turns!
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "/clear".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 5 && turn_done(t, turns)
    })
    .await;
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Fresh topic".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 6 && turn_done(t, turns)
    })
    .await;
    core.handle(Request::SetThreadHarness {
        thread_id: thread.id.clone(),
        harness: HarnessId("a".into()),
        model: None,
        effort: None,
    })
    .await
    .unwrap();
    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "Summarize fresh".into(),
        attachments: vec![],
    })
    .await
    .unwrap();
    wait_for(&core, &thread.id, |t, turns| {
        turns.len() == 7 && turn_done(t, turns)
    })
    .await;

    let last_a = a_seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        last_a.0, None,
        "pre-clear native session must not be resumed after /clear"
    );
    let h = last_a.2.expect("post-clear full handoff");
    assert!(h.header.contains("full conversation"), "{}", h.header);
    assert!(h.inline.contains("Fresh topic"), "{}", h.inline);
    assert!(
        !h.inline.contains("Old secret context"),
        "pre-clear context must not leak across /clear: {}",
        h.inline
    );
    core.shutdown().await;
}

#[tokio::test]
async fn set_thread_harness_is_rejected_while_turn_is_running() {
    let f = fixture();
    let work = tempfile::tempdir().unwrap();
    let thread = new_thread(&f.core, work.path()).await;
    f.core
        .handle(Request::SendMessage {
            thread_id: thread.id.clone(),
            text: "slow task".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    wait_for(&f.core, &thread.id, |t, _| {
        t.status == ThreadStatus::Running
    })
    .await;
    let err = f
        .core
        .handle(Request::SetThreadHarness {
            thread_id: thread.id.clone(),
            harness: HarnessId(HarnessId::FAKE.into()),
            model: None,
            effort: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let _ = f
        .core
        .handle(Request::Interrupt {
            thread_id: thread.id.clone(),
        })
        .await;
    wait_for(&f.core, &thread.id, turn_done).await;
}

#[tokio::test]
async fn automation_reuse_thread_appends_turns_to_same_thread() {
    use loft_protocol::{AutomationSpec, Schedule};
    let f = fixture();
    let project = new_thread(&f.core, f._dir.path()).await.project_id;
    let Response::Automation { automation } = f
        .core
        .handle(Request::SaveAutomation {
            id: None,
            spec: AutomationSpec {
                name: "Persistent check".into(),
                prompt: "run check".into(),
                project_id: project,
                schedule: Schedule::Interval { minutes: 60 },
                enabled: false,
                harness: Some(HarnessId(HarnessId::FAKE.into())),
                model: None,
                effort: None,
                permission_mode: Some(PermissionMode::FullAccess),
                worktree: false,
                reuse_thread: true,
            },
            from: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected automation");
    };

    let Response::Thread { thread: first } = f
        .core
        .handle(Request::RunAutomation {
            id: automation.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected thread");
    };
    wait_for(&f.core, &first.id, turn_done).await;

    let Response::Thread { thread: second } = f
        .core
        .handle(Request::RunAutomation {
            id: automation.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected thread");
    };
    wait_for(&f.core, &second.id, turn_done).await;

    assert_eq!(first.id, second.id);
    let turns = f.core.with_store(|s| s.turns(&first.id)).unwrap();
    assert_eq!(turns.len(), 2);
}

#[tokio::test]
async fn prompts_save_list_and_delete_round_trip() {
    use loft_protocol::PromptScope;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            config_file: Some(home.join("config.toml")),
            chats_dir: home.join("chats"),
            flush_interval: Duration::from_millis(20),
            ..Default::default()
        },
    );
    let work = tempfile::tempdir().unwrap();
    let thread = new_thread(&core, work.path()).await;

    let Response::Prompts { prompts } = core
        .handle(Request::SavePrompt {
            project_id: Some(thread.project_id.clone()),
            scope: PromptScope::Project,
            id: String::new(),
            name: "Security Audit".into(),
            description: "Check endpoints".into(),
            body: "Inspect every route.".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected prompts");
    };
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].id, "security-audit");
    assert_eq!(prompts[0].scope, PromptScope::Project);

    let Response::Prompts { prompts } = core
        .handle(Request::SavePrompt {
            project_id: Some(thread.project_id.clone()),
            scope: PromptScope::User,
            id: "global-review".into(),
            name: "Global Review".into(),
            description: String::new(),
            body: "Review carefully.".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected prompts");
    };
    assert_eq!(prompts.len(), 2);

    let Response::Prompts { prompts } = core
        .handle(Request::DeletePrompt {
            project_id: Some(thread.project_id.clone()),
            scope: PromptScope::Project,
            id: "security-audit".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected prompts");
    };
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].id, "global-review");
}

#[tokio::test]
async fn git_file_action_stages_unstages_and_discards() {
    use loft_protocol::GitFileActionKind;
    let f = fixture();
    let work = tempfile::tempdir().unwrap();
    let p = work.path();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(p)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "t@e.com"]);
    run_git(&["config", "user.name", "Test"]);
    // Git for Windows turns line endings into CRLF by default.
    run_git(&["config", "core.autocrlf", "false"]);
    std::fs::write(p.join("a.txt"), "one\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);

    let thread = new_thread(&f.core, p).await;
    std::fs::write(p.join("a.txt"), "two\n").unwrap();

    f.core
        .handle(Request::GitFileAction {
            thread_id: thread.id.clone(),
            path: "a.txt".into(),
            action: GitFileActionKind::Stage,
        })
        .await
        .unwrap();
    f.core
        .handle(Request::GitFileAction {
            thread_id: thread.id.clone(),
            path: "a.txt".into(),
            action: GitFileActionKind::Unstage,
        })
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "two\n");

    f.core
        .handle(Request::GitFileAction {
            thread_id: thread.id.clone(),
            path: "a.txt".into(),
            action: GitFileActionKind::Discard,
        })
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "one\n");

    // Path traversal is rejected.
    let err = f
        .core
        .handle(Request::GitFileAction {
            thread_id: thread.id.clone(),
            path: "../escape.txt".into(),
            action: GitFileActionKind::Discard,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
}

#[tokio::test]
async fn verify_checks_and_hunk_patch() {
    let f = fixture();
    let work = tempfile::tempdir().unwrap();
    let p = work.path();
    std::fs::create_dir_all(p.join(".agentloft")).unwrap();
    // Checks run in `cmd` on Windows, where `;` separates nothing.
    let fail = if cfg!(windows) {
        "echo nope>&2& exit 2"
    } else {
        "echo nope >&2; exit 2"
    };
    std::fs::write(
        p.join(".agentloft/config.toml"),
        format!(
            "[[verify]]\nname = \"Pass\"\ncommand = \"echo ok\"\n\n[[verify]]\nname = \"Fail\"\ncommand = \"{fail}\"\n"
        ),
    )
    .unwrap();

    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(p)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "t@e.com"]);
    run_git(&["config", "user.name", "Test"]);
    // Git for Windows turns line endings into CRLF by default.
    run_git(&["config", "core.autocrlf", "false"]);
    std::fs::write(p.join("h.txt"), "a\nb\n").unwrap();
    run_git(&["add", "h.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);

    let thread = new_thread(&f.core, p).await;
    let Response::VerifyChecks { checks } = f
        .core
        .handle(Request::ListVerifyChecks {
            project_id: thread.project_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected VerifyChecks");
    };
    assert_eq!(checks.len(), 2);

    let Response::VerifyResults { results } = f
        .core
        .handle(Request::RunVerify {
            thread_id: thread.id.clone(),
            check: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected VerifyResults");
    };
    assert_eq!(results.len(), 2);
    assert!(results[0].passed);
    assert_eq!(results[0].output, "ok");
    assert!(!results[1].passed);
    assert_eq!(results[1].exit_code, Some(2));
    assert!(results[1].output.contains("nope"));

    // Hunk patch apply & path traversal guard.
    std::fs::write(p.join("h.txt"), "A\nb\n").unwrap();
    let patch =
        "diff --git a/h.txt b/h.txt\n--- a/h.txt\n+++ b/h.txt\n@@ -1,2 +1,2 @@\n-a\n+A\n b\n";
    f.core
        .handle(Request::GitApplyPatch {
            thread_id: thread.id.clone(),
            patch: patch.into(),
            cached: false,
            reverse: true,
        })
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(p.join("h.txt")).unwrap(), "a\nb\n");

    let bad_patch = "--- a/../escape.txt\n+++ b/../escape.txt\n@@ -1 +1 @@\n-a\n+b\n";
    let err = f
        .core
        .handle(Request::GitApplyPatch {
            thread_id: thread.id.clone(),
            patch: bad_patch.into(),
            cached: false,
            reverse: false,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadRequest);
}

#[tokio::test]
async fn a_newer_agentloft_is_found_downloaded_and_checked() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let sum = "ab".repeat(32);
    let assets: Vec<_> = [
        "Agentloft-macos-arm64.dmg",
        "Agentloft-windows-x64-setup.exe",
        "Agentloft-linux-x64.tar.gz",
    ]
    .iter()
    .map(|name| {
        serde_json::json!({
            "name": name, "size": 3, "digest": format!("sha256:{sum}"),
            "browser_download_url": format!(
                "https://github.com/agentloft/agentloft/releases/download/v99.0.0/{name}"
            ),
        })
    })
    .collect();
    let body = serde_json::json!([{
        "tag_name": "v99.0.0", "body": "## What's new\n- Things", "assets": assets,
    }])
    .to_string();
    let (asked, fetched) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (a, f) = (asked.clone(), fetched.clone());
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            fetch: Some(Arc::new(move |_| {
                a.fetch_add(1, Ordering::SeqCst);
                Ok(body.clone())
            })),
            // The first download arrives damaged.
            download: Some(Arc::new(move |_, file, _, on_progress| {
                std::fs::write(file, "new")?;
                on_progress(3);
                let first = f.fetch_add(1, Ordering::SeqCst) == 0;
                Ok(if first {
                    "00".repeat(32)
                } else {
                    "ab".repeat(32)
                })
            })),
            updates_dir: dir.path().join("updates"),
            ..Default::default()
        },
    );
    let check = || async {
        match core.handle(Request::CheckAppUpdate { force: false }).await {
            Ok(Response::AppUpdate { update }) => update,
            other => panic!("{other:?}"),
        }
    };
    let update = check().await;
    assert!(update.update_available && !update.downloaded);
    assert_eq!(update.notes[0].changes.as_deref(), Some("- Things"));
    if update.download_size.is_none() {
        return; // No release for this platform.
    }
    let download = |version: &str| {
        core.handle(Request::DownloadAppUpdate {
            version: version.into(),
        })
    };
    assert!(download("98.0.0").await.is_err());
    let damaged = download("99.0.0").await.unwrap_err();
    assert!(damaged.message.contains("checksum"), "{}", damaged.message);
    assert!(!check().await.downloaded);
    let Response::AppUpdateReady { path, .. } = download("99.0.0").await.unwrap() else {
        panic!("expected AppUpdateReady");
    };
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    assert!(check().await.downloaded);
    // Once checked it isn't fetched again, and GitHub was asked once.
    download("99.0.0").await.unwrap();
    assert_eq!(fetched.load(Ordering::SeqCst), 2);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn app_update_reports_download_progress_while_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let sum = "ab".repeat(32);
    let assets: Vec<_> = [
        "Agentloft-macos-arm64.dmg",
        "Agentloft-windows-x64-setup.exe",
        "Agentloft-linux-x64.tar.gz",
    ]
    .iter()
    .map(|name| {
        serde_json::json!({
            "name": name, "size": 100, "digest": format!("sha256:{sum}"),
            "browser_download_url": format!(
                "https://github.com/agentloft/agentloft/releases/download/v99.0.0/{name}"
            ),
        })
    })
    .collect();
    let body = serde_json::json!([{
        "tag_name": "v99.0.0", "body": "## What's new\n- Progress", "assets": assets,
    }])
    .to_string();
    let (half_tx, half_rx) = tokio::sync::oneshot::channel();
    let (finish_tx, finish_rx) = std::sync::mpsc::channel();
    let half_tx = Arc::new(std::sync::Mutex::new(Some(half_tx)));
    let finish_rx = Arc::new(std::sync::Mutex::new(finish_rx));
    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(FakeHarness)],
        CoreOptions {
            fetch: Some(Arc::new(move |_| Ok(body.clone()))),
            download: Some(Arc::new(move |_, file, _, on_progress| {
                std::fs::write(file, "half")?;
                on_progress(42);
                if let Some(tx) = half_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = finish_rx.lock().unwrap().recv();
                std::fs::write(file, "done")?;
                on_progress(100);
                Ok("ab".repeat(32))
            })),
            updates_dir: dir.path().join("updates"),
            ..Default::default()
        },
    );
    let Response::AppUpdate { update } = core
        .handle(Request::CheckAppUpdate { force: false })
        .await
        .unwrap()
    else {
        panic!("expected AppUpdate");
    };
    if update.download_size.is_none() {
        return; // No release for this platform.
    }
    assert_eq!(update.downloaded_bytes, None);
    let dl = {
        let core = core.clone();
        tokio::spawn(async move {
            core.handle(Request::DownloadAppUpdate {
                version: "99.0.0".into(),
            })
            .await
        })
    };
    half_rx.await.unwrap();
    let Response::AppUpdate { update: during } = core
        .handle(Request::CheckAppUpdate { force: false })
        .await
        .unwrap()
    else {
        panic!("expected AppUpdate");
    };
    assert!(!during.downloaded);
    assert_eq!(during.downloaded_bytes, Some(42));
    let _ = finish_tx.send(());
    dl.await.unwrap().unwrap();
    let Response::AppUpdate { update: after } = core
        .handle(Request::CheckAppUpdate { force: false })
        .await
        .unwrap()
    else {
        panic!("expected AppUpdate");
    };
    assert!(after.downloaded);
    assert_eq!(after.downloaded_bytes, None);
}

#[tokio::test]
async fn workspace_snapshot_dedupes_commands_and_indexed_item_pages_match() {
    let f = fixture();
    let dir = tempfile::tempdir().unwrap();
    let t1 = new_thread(&f.core, dir.path()).await;
    let t2 = new_thread(&f.core, dir.path()).await;

    // Attach slash commands to both threads of the same harness.
    let mut t1_cmd = t1.clone();
    t1_cmd.slash_commands = vec!["help".into(), "compact".into()];
    t1_cmd.updated_at_ms = 100;
    let mut t2_cmd = t2.clone();
    t2_cmd.slash_commands = vec!["help".into(), "compact".into()];
    t2_cmd.updated_at_ms = 200;
    f.core
        .commit(vec![
            Event::ThreadUpdated { thread: t1_cmd },
            Event::ThreadUpdated { thread: t2_cmd },
        ])
        .unwrap();

    // Workspace snapshot keeps commands on only the newest thread per harness.
    let Snapshot::Workspace { threads, .. } = f.core.snapshot(&Topic::Workspace).unwrap() else {
        panic!("expected Workspace snapshot");
    };
    let with_cmds: Vec<&ThreadId> = threads
        .iter()
        .filter(|t| !t.slash_commands.is_empty())
        .map(|t| &t.id)
        .collect();
    assert_eq!(with_cmds, vec![&t2.id]);

    // Thread snapshot still carries the older thread's full commands.
    let Snapshot::Thread { thread, .. } = f.core.snapshot(&Topic::Thread(t1.id.clone())).unwrap()
    else {
        panic!("expected Thread snapshot");
    };
    assert_eq!(thread.slash_commands, ["help", "compact"]);

    // Verify `load_item_page` matches `item_pages::page` when total items > WHOLE_UP_TO.
    let mut events = Vec::new();
    let mut ord = 1u64;
    let turn = loft_protocol::TurnId::new();
    let parent = ItemId::new();
    events.push(Event::ItemUpserted {
        item: Item {
            id: parent.clone(),
            thread_id: t1.id.clone(),
            turn_id: Some(turn.clone()),
            ordinal: ord,
            status: ItemStatus::Completed,
            body: ItemBody::ToolCall {
                tool: "Task".into(),
                tool_kind: loft_protocol::ToolKind::Subagent,
                title: "Subagent".into(),
                input: serde_json::json!({}),
                output: None,
                is_error: false,
                images: Vec::new(),
            },
            updated_at_ms: 10,
            parent_id: None,
            started_at_ms: None,
        },
    });
    ord += 1;
    for k in 0..1510 {
        events.push(Event::ItemUpserted {
            item: Item {
                id: ItemId::new(),
                thread_id: t1.id.clone(),
                turn_id: None,
                ordinal: ord,
                status: ItemStatus::Completed,
                body: ItemBody::AssistantMessage {
                    text: format!("step {k}"),
                },
                updated_at_ms: 10 + k as i64,
                parent_id: Some(parent.clone()),
                started_at_ms: None,
            },
        });
        ord += 1;
    }
    f.core.commit(events).unwrap();

    let (fast, full) = f
        .core
        .with_store(|s| {
            let fast = load_item_page(s, &t1.id, None)?;
            let full = item_pages::page(s.items(&t1.id)?, None);
            Ok((fast, full))
        })
        .unwrap();
    assert_eq!(fast, full);
    // Parent + last subagent message only (not all 1510 subagent items).
    assert_eq!(fast.items.len(), 2);

    // `ItemsPage::Steps` fetches all 1510 subagent items directly via index.
    let Response::Items { items, older } = f
        .core
        .thread_items(&t1.id, loft_protocol::ItemsPage::Steps { of: parent })
        .unwrap()
    else {
        panic!("expected Items");
    };
    assert!(!older);
    assert_eq!(items.len(), 1510);
}

#[tokio::test]
async fn session_uses_updated_login_env_after_cold_boot() {
    struct EnvCheckingHarness {
        seen_paths: Arc<Mutex<Vec<String>>>,
    }

    impl Harness for EnvCheckingHarness {
        fn id(&self) -> HarnessId {
            FakeHarness.id()
        }

        fn capabilities(&self) -> loft_harness::Capabilities {
            FakeHarness.capabilities()
        }

        fn open_session(
            &self,
            cfg: loft_harness::SessionConfig,
        ) -> anyhow::Result<loft_harness::SessionHandle> {
            let path = cfg.env.get("PATH").cloned().unwrap_or_default();
            self.seen_paths.lock().unwrap().push(path.clone());
            if !path.contains("/fresh/login/bin") {
                anyhow::bail!("binary not found on PATH: {path}");
            }
            FakeHarness.open_session(cfg)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let seen_paths = Arc::new(Mutex::new(Vec::new()));
    let (env_tx, env_rx) = tokio::sync::watch::channel(false);
    let mut initial = HashMap::new();
    initial.insert("PATH".into(), "/usr/bin:/bin".into());

    let core = Core::new(
        Store::open(&dir.path().join("db.sqlite")).unwrap(),
        vec![Arc::new(EnvCheckingHarness {
            seen_paths: seen_paths.clone(),
        })],
        CoreOptions {
            env: Arc::new(initial),
            env_ready: Some(env_rx),
            ..Default::default()
        },
    );
    let thread = new_thread(&core, dir.path()).await;

    let updater = core.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut fresh = HashMap::new();
        fresh.insert("PATH".into(), "/fresh/login/bin:/usr/bin:/bin".into());
        updater.update_env(Arc::new(fresh));
        let _ = env_tx.send(true);
    });

    core.handle(Request::SendMessage {
        thread_id: thread.id.clone(),
        text: "hello after cold boot".into(),
        attachments: vec![],
    })
    .await
    .expect("session should wait for env_ready and use updated live env");

    let seen = seen_paths.lock().unwrap().clone();
    assert_eq!(seen, vec!["/fresh/login/bin:/usr/bin:/bin".to_owned()]);
    core.shutdown().await;
}

/// A thread whose commands printed megabytes still opens on a phone: clients
/// get the start of each output, however they ask; the store keeps it all.
#[tokio::test]
async fn clients_get_huge_tool_outputs_cut() {
    let f = fixture();
    let dir = tempfile::tempdir().unwrap();
    let thread = new_thread(&f.core, dir.path()).await;
    let huge = "A".repeat(1 << 20);
    let parent = ItemId::new();
    let call = |id: &ItemId, ordinal, parent_id| Event::ItemUpserted {
        item: Item {
            id: id.clone(),
            thread_id: thread.id.clone(),
            turn_id: None,
            ordinal,
            status: ItemStatus::Completed,
            body: ItemBody::ToolCall {
                tool: "Bash".into(),
                tool_kind: loft_protocol::ToolKind::Command,
                title: "base64 narration.wav".into(),
                input: serde_json::json!({}),
                output: Some(huge.clone()),
                is_error: false,
                images: Vec::new(),
            },
            updated_at_ms: 10,
            parent_id,
            started_at_ms: None,
        },
    };
    f.core
        .commit(vec![
            call(&parent, 1, None),
            call(&ItemId::new(), 2, Some(parent.clone())),
        ])
        .unwrap();
    let longest = |items: &[Item]| {
        items
            .iter()
            .filter_map(|i| match &i.body {
                ItemBody::ToolCall { output, .. } => output.as_ref().map(String::len),
                _ => None,
            })
            .max()
            .unwrap()
    };

    let Snapshot::Thread { items, .. } =
        f.core.snapshot(&Topic::Thread(thread.id.clone())).unwrap()
    else {
        panic!("expected Thread snapshot");
    };
    assert_eq!(items.len(), 2);
    assert!(longest(&items) <= loft_protocol::OUTPUT_SENT);
    for page in [
        loft_protocol::ItemsPage::Steps { of: parent },
        loft_protocol::ItemsPage::Before { ordinal: 2 },
    ] {
        let Response::Items { items, .. } = f.core.thread_items(&thread.id, page).unwrap() else {
            panic!("expected Items");
        };
        assert!(longest(&items) <= loft_protocol::OUTPUT_SENT);
    }

    let stored = f.core.with_store(|s| s.items(&thread.id)).unwrap();
    assert_eq!(longest(&stored), huge.len());
}

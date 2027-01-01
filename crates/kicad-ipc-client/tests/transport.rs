//! NNG `inproc://` protocol and no-retry semantics tests for
//! `kicad-ipc-client`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration test helpers panic on unexpected transport or decode failures"
)]

use std::{sync::mpsc, thread, time::Duration};

use kicad_ipc_client::{
    Client, DrcTaskOptions, Error,
    proto::kiapi::{
        board::tasks::{DrcTaskResult, GetDrcTaskResult, StartDrcTask, StartRefillZonesTask},
        common::{
            ApiRequest, ApiResponse, ApiResponseHeader, ApiResponseStatus, ApiStatusCode,
            commands::{
                CreateDocument, CreateItems, CreateItemsResponse, DeleteItems, DeleteItemsResponse,
                GetLibraryStatuses, GetVersion, GetVersionResponse, ItemCreationResult,
                ItemDeletionResult, ItemDeletionStatus, ItemStatus, ItemStatusCode,
                LibraryStatusResponse, OpenDocumentResponse, Ping,
            },
            tasks::{GetTaskStatus, StartTaskResponse, TaskState, TaskStatusResponse, TaskToken},
            types::{
                DocumentSpecifier, DocumentType, ItemRequestStatus, KiCadVersion, Kiid,
                LibraryLoadStatus, LibraryStatusEntry, LibraryTableScope,
            },
        },
        schematic::tasks::StartErcTask,
    },
};
use nng::{
    Protocol, Socket,
    options::{Options, RecvTimeout},
};
use prost::Message;
use prost_types::Any;

fn peer(test_name: &str) -> (String, Socket) {
    let url = format!("inproc://kicad-ipc-test-{}-{test_name}", std::process::id());
    let socket = Socket::new(Protocol::Rep0).expect("create REP0 socket");
    socket
        .set_opt::<RecvTimeout>(Some(Duration::from_secs(3)))
        .expect("set REP0 recv timeout");
    socket.listen(&url).expect("listen on inproc URL");
    (url, socket)
}

fn spawn_responder(
    test_name: &str,
    respond: impl FnOnce(&Socket) + Send + 'static,
) -> (String, thread::JoinHandle<Socket>) {
    let (url, server) = peer(test_name);
    let responder = thread::spawn(move || {
        respond(&server);
        // NNG can still be delivering the last reply when send returns. Keep
        // the socket in the join handle until the client finishes its call.
        server
    });
    (url, responder)
}

fn receive(socket: &Socket) -> ApiRequest {
    ApiRequest::decode(socket.recv().expect("recv request").as_slice()).expect("decode ApiRequest")
}

fn reply(socket: &Socket, payload: Any) {
    let response = ApiResponse {
        header: Some(ApiResponseHeader {
            kicad_token: "instance-token".into(),
        }),
        status: Some(ApiResponseStatus {
            status: ApiStatusCode::AsOk as i32,
            ..Default::default()
        }),
        message: Some(payload),
    };
    socket
        .send(response.encode_to_vec().as_slice())
        .expect("send ApiResponse");
}

fn reply_status(socket: &Socket, status: ApiStatusCode, error_message: &str) {
    let response = ApiResponse {
        header: Some(ApiResponseHeader {
            kicad_token: "instance-token".into(),
        }),
        status: Some(ApiResponseStatus {
            status: status as i32,
            error_message: error_message.into(),
        }),
        message: None,
    };
    socket
        .send(response.encode_to_vec().as_slice())
        .expect("send error ApiResponse");
}

#[test]
fn typed_envelopes_preserve_client_name_and_learn_instance_token() {
    let (url, responder) = spawn_responder("token", |server| {
        let first = receive(server);
        let header = first.header.expect("first header");
        assert_eq!(header.client_name, "test-client");
        assert!(header.kicad_token.is_empty());
        let any = first.message.expect("first Any");
        assert_eq!(
            any.type_url,
            "type.googleapis.com/kiapi.common.commands.Ping"
        );
        any.to_msg::<Ping>().expect("Ping payload");
        reply(server, Any::from_msg(&()).expect("Empty Any"));

        let second = receive(server);
        assert_eq!(
            second.header.expect("second header").kicad_token,
            "instance-token"
        );
        second
            .message
            .expect("second Any")
            .to_msg::<GetVersion>()
            .expect("GetVersion payload");
        reply(
            server,
            Any::from_msg(&GetVersionResponse {
                version: Some(KiCadVersion {
                    major: 11,
                    minor: 0,
                    ..Default::default()
                }),
            })
            .expect("GetVersionResponse Any"),
        );
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    assert!(!client.is_headless());
    client.ping().expect("ping");
    assert_eq!(client.version().expect("version").major, 11);
    responder.join().expect("responder finished");
}

#[test]
fn rejects_unexpected_any_response_type() {
    let (url, responder) = spawn_responder("wrong-type", |server| {
        receive(server);
        reply(
            server,
            Any::from_msg(&GetVersionResponse::default()).expect("wrong response Any"),
        );
        receive(server);
        reply(server, Any::from_msg(&()).expect("Empty Any"));
    });
    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    assert!(matches!(client.ping(), Err(Error::Response(_))));
    assert!(
        format!("{client:?}").contains("connected: false"),
        "protocol response error must drop the active socket"
    );
    client
        .ping()
        .expect("subsequent call re-dials cleanly after protocol error");
    responder.join().expect("responder finished");
}

#[test]
fn lost_write_reply_is_never_replayed_to_a_reconnected_peer() {
    let (url, server) = peer("lost-write");
    let endpoint = url.clone();
    let responder = thread::spawn(move || {
        let request = receive(&server);
        request
            .message
            .expect("write Any")
            .to_msg::<CreateDocument>()
            .expect("CreateDocument payload");
        drop(server);

        let replacement = Socket::new(Protocol::Rep0).expect("replacement REP0");
        replacement
            .set_opt::<RecvTimeout>(Some(Duration::from_millis(450)))
            .expect("set recv timeout");
        replacement
            .listen(&endpoint)
            .expect("re-listen on endpoint");
        assert_eq!(replacement.recv().unwrap_err(), nng::Error::TimedOut);
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_millis(350)).expect("connect");
    let write = CreateDocument {
        r#type: DocumentType::DoctypePcb as i32,
        path: "probe.kicad_pcb".into(),
    };
    let error = client
        .request::<_, OpenDocumentResponse>(&write)
        .unwrap_err();
    assert!(matches!(error, Error::Transport(_)));
    assert!(error.to_string().contains("may have taken effect"));
    responder.join().expect("responder finished");
}

#[test]
fn receive_timeout_discards_late_reply_before_the_next_call() {
    let (finished, timed_out) = mpsc::channel();
    let (url, responder) = spawn_responder("late-reply", move |server| {
        receive(server)
            .message
            .expect("write Any")
            .to_msg::<CreateDocument>()
            .expect("CreateDocument");
        timed_out
            .recv_timeout(Duration::from_secs(3))
            .expect("wait for client timeout");
        reply(
            server,
            Any::from_msg(&OpenDocumentResponse::default()).expect("late reply Any"),
        );
        receive(server)
            .message
            .expect("ping Any")
            .to_msg::<Ping>()
            .expect("Ping");
        reply(server, Any::from_msg(&()).expect("Empty Any"));
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_millis(300)).expect("connect");
    let write = CreateDocument {
        r#type: DocumentType::DoctypeSchematic as i32,
        path: "late.kicad_sch".into(),
    };
    assert!(matches!(
        client.request::<_, OpenDocumentResponse>(&write),
        Err(Error::Transport(nng::Error::TimedOut))
    ));
    finished.send(()).expect("signal responder");
    client.ping().expect("fresh ping after timeout");
    responder.join().expect("responder finished");
}

#[test]
fn with_timeout_applies_override_and_restores_previous_timeout() {
    let (url, responder) = spawn_responder("with-timeout", |server| {
        receive(server);
        reply(server, Any::from_msg(&()).expect("Empty Any"));
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    assert_eq!(client.timeout(), Duration::from_secs(2));

    client
        .with_timeout(Duration::from_secs(15), |c| {
            assert_eq!(c.timeout(), Duration::from_secs(15));
            c.ping()
        })
        .expect("ping with temporary timeout");

    assert_eq!(client.timeout(), Duration::from_secs(2));
    responder.join().expect("responder finished");
}

#[test]
fn refill_zones_polls_async_task_status_until_completed() {
    let (url, responder) = spawn_responder("refill-task", |server| {
        receive(server)
            .message
            .expect("StartRefillZonesTask Any")
            .to_msg::<StartRefillZonesTask>()
            .expect("StartRefillZonesTask");
        reply(
            server,
            Any::from_msg(&StartTaskResponse {
                token: Some(TaskToken {
                    value: "zone-task-1".into(),
                }),
            })
            .expect("StartTaskResponse Any"),
        );

        let poll1 = receive(server)
            .message
            .expect("GetTaskStatus Any")
            .to_msg::<GetTaskStatus>()
            .expect("GetTaskStatus");
        assert_eq!(poll1.token.expect("token").value, "zone-task-1");
        reply(
            server,
            Any::from_msg(&TaskStatusResponse {
                state: TaskState::TsRunning as i32,
                error_message: String::new(),
            })
            .expect("running status Any"),
        );

        let poll2 = receive(server)
            .message
            .expect("GetTaskStatus Any")
            .to_msg::<GetTaskStatus>()
            .expect("GetTaskStatus");
        assert_eq!(poll2.token.expect("token").value, "zone-task-1");
        reply(
            server,
            Any::from_msg(&TaskStatusResponse {
                state: TaskState::TsCompleted as i32,
                error_message: String::new(),
            })
            .expect("completed status Any"),
        );
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };
    client
        .refill_zones(&board, Vec::new(), Duration::from_secs(2))
        .expect("async zone refill succeeds");
    responder.join().expect("responder finished");
}

#[test]
fn refill_zones_surfaces_api_status_errors_without_legacy_fallback() {
    let (url, responder) = spawn_responder("refill-error", |server| {
        receive(server)
            .message
            .expect("StartRefillZonesTask Any")
            .to_msg::<StartRefillZonesTask>()
            .expect("StartRefillZonesTask");
        reply_status(server, ApiStatusCode::AsUnhandled, "unsupported");
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };
    let err = client
        .refill_zones(&board, Vec::new(), Duration::from_secs(2))
        .expect_err("AS_UNHANDLED should fail closed without legacy fallback");
    assert!(
        matches!(
            err,
            Error::Api {
                code: ApiStatusCode::AsUnhandled,
                ..
            }
        ),
        "expected Error::Api(AsUnhandled), got: {err:?}"
    );
    responder.join().expect("responder finished");
}

#[test]
fn wait_for_task_returns_timeout_when_deadline_elapses_during_status_poll() {
    let (url, responder) = spawn_responder("task-timeout", |server| {
        receive(server)
            .message
            .expect("StartRefillZonesTask Any")
            .to_msg::<StartRefillZonesTask>()
            .expect("StartRefillZonesTask");
        reply(
            server,
            Any::from_msg(&StartTaskResponse {
                token: Some(TaskToken {
                    value: "slow-zone-task".into(),
                }),
            })
            .expect("StartTaskResponse Any"),
        );

        receive(server)
            .message
            .expect("GetTaskStatus Any")
            .to_msg::<GetTaskStatus>()
            .expect("GetTaskStatus");
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };
    let err = client
        .refill_zones(&board, Vec::new(), Duration::from_millis(120))
        .expect_err("task wait should time out");
    assert!(
        matches!(err, Error::Timeout(_)),
        "expected Error::Timeout, got: {err:?}"
    );
    responder.join().expect("responder finished");
}

#[test]
fn wait_for_task_preserves_transport_timeout_when_poll_budget_remains() {
    let (url, responder) = spawn_responder("task-rpc-timeout", |server| {
        receive(server)
            .message
            .expect("StartRefillZonesTask Any")
            .to_msg::<StartRefillZonesTask>()
            .expect("StartRefillZonesTask");
        reply(
            server,
            Any::from_msg(&StartTaskResponse {
                token: Some(TaskToken {
                    value: "hung-zone-task".into(),
                }),
            })
            .expect("StartTaskResponse Any"),
        );

        receive(server)
            .message
            .expect("GetTaskStatus Any")
            .to_msg::<GetTaskStatus>()
            .expect("GetTaskStatus");
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_millis(80)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };
    let err = client
        .refill_zones(&board, Vec::new(), Duration::from_secs(2))
        .expect_err("per-RPC timeout before deadline should surface transport timeout");
    assert!(
        matches!(err, Error::Transport(nng::Error::TimedOut)),
        "expected Error::Transport(TimedOut), got: {err:?}"
    );
    responder.join().expect("responder finished");
}

#[test]
fn wait_for_task_keeps_socket_connected_when_running_task_times_out() {
    let (url, responder) = spawn_responder("task-running-timeout", |server| {
        receive(server)
            .message
            .expect("StartRefillZonesTask Any")
            .to_msg::<StartRefillZonesTask>()
            .expect("StartRefillZonesTask");
        reply(
            server,
            Any::from_msg(&StartTaskResponse {
                token: Some(TaskToken {
                    value: "never-ending-zone-task".into(),
                }),
            })
            .expect("StartTaskResponse Any"),
        );

        loop {
            let req = receive(server).message.expect("request Any");
            if req.to_msg::<GetTaskStatus>().is_ok() {
                reply(
                    server,
                    Any::from_msg(&TaskStatusResponse {
                        state: TaskState::TsRunning as i32,
                        error_message: String::new(),
                    })
                    .expect("TaskStatusResponse Any"),
                );
            } else {
                req.to_msg::<Ping>().expect("Ping after task timeout");
                reply(server, Any::from_msg(&()).expect("Empty Any"));
                break;
            }
        }
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };
    let err = client
        .refill_zones(&board, Vec::new(), Duration::from_millis(150))
        .expect_err("running task should time out");
    assert!(
        matches!(err, Error::Timeout(_)),
        "expected Error::Timeout, got: {err:?}"
    );
    assert!(
        format!("{client:?}").contains("connected: true"),
        "polling timeout must not tear down a healthy socket"
    );
    client
        .ping()
        .expect("subsequent call reuses the healthy socket");
    responder.join().expect("responder finished");
}

#[test]
fn wait_for_libraries_honors_remaining_budget_and_times_out_on_deadline() {
    let loading_reply = || {
        Any::from_msg(&LibraryStatusResponse {
            libraries: vec![LibraryStatusEntry {
                status: LibraryLoadStatus::LlsLoading as i32,
                ..Default::default()
            }],
        })
        .expect("loading LibraryStatusResponse Any")
    };
    let loaded_reply = || {
        Any::from_msg(&LibraryStatusResponse {
            libraries: vec![LibraryStatusEntry {
                status: LibraryLoadStatus::LlsLoaded as i32,
                ..Default::default()
            }],
        })
        .expect("loaded LibraryStatusResponse Any")
    };

    // 1. When timeout < poll_interval, wait_for_libraries clamps the sleep
    //    interval and keeps polling through the remaining budget (rather than
    //    bailing once remaining <= poll_interval) so completion on a later poll
    //    is still observed.
    let (complete_url, complete_responder) =
        spawn_responder("library-wait-short-complete", move |server| {
            for _ in 0..2 {
                receive(server)
                    .message
                    .expect("loading GetLibraryStatuses Any")
                    .to_msg::<GetLibraryStatuses>()
                    .expect("GetLibraryStatuses");
                reply(server, loading_reply());
            }

            receive(server)
                .message
                .expect("final GetLibraryStatuses Any")
                .to_msg::<GetLibraryStatuses>()
                .expect("GetLibraryStatuses");
            reply(server, loaded_reply());
        });

    let mut complete_client =
        Client::connect(&complete_url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let statuses = complete_client
        .wait_for_libraries(
            &[],
            LibraryTableScope::LtsBoth,
            Duration::from_millis(400),
            Duration::from_millis(500),
        )
        .expect("short library wait should observe completion on follow-up poll");
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].status(), LibraryLoadStatus::LlsLoaded);
    complete_responder
        .join()
        .expect("complete responder finished");

    // 2. When libraries stay in LLS_LOADING past the budget, wait_for_libraries
    //    returns Error::Timeout without tearing down the healthy socket.
    let (short_url, short_responder) =
        spawn_responder("library-wait-short-timeout", move |server| {
            loop {
                let req = receive(server).message.expect("request Any");
                if req.to_msg::<GetLibraryStatuses>().is_ok() {
                    reply(server, loading_reply());
                } else {
                    req.to_msg::<Ping>().expect("Ping after library timeout");
                    reply(server, Any::from_msg(&()).expect("Empty Any"));
                    break;
                }
            }
        });

    let mut short_client =
        Client::connect(&short_url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let short_budget_err = short_client
        .wait_for_libraries(
            &[],
            LibraryTableScope::LtsBoth,
            Duration::from_millis(150),
            Duration::from_millis(500),
        )
        .expect_err("short library wait should time out");
    assert!(
        matches!(short_budget_err, Error::Timeout(_)),
        "expected Error::Timeout, got: {short_budget_err:?}"
    );
    assert!(
        format!("{short_client:?}").contains("connected: true"),
        "polling timeout must not tear down a healthy socket"
    );
    short_client
        .ping()
        .expect("subsequent call reuses the healthy socket");
    short_responder.join().expect("short responder finished");

    // 3. When a status poll blocks past the deadline, wait_for_libraries
    //    classifies the deadline-bounded timeout as Error::Timeout.
    let (blocked_url, blocked_responder) = spawn_responder("library-wait-blocked", |server| {
        receive(server)
            .message
            .expect("blocked GetLibraryStatuses Any")
            .to_msg::<GetLibraryStatuses>()
            .expect("GetLibraryStatuses");
    });

    let mut blocked_client =
        Client::connect(&blocked_url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let blocked_err = blocked_client
        .wait_for_libraries(
            &[],
            LibraryTableScope::LtsBoth,
            Duration::from_millis(100),
            Duration::from_millis(50),
        )
        .expect_err("blocked library status poll should time out");
    assert!(
        matches!(blocked_err, Error::Timeout(_)),
        "expected Error::Timeout, got: {blocked_err:?}"
    );
    blocked_responder
        .join()
        .expect("blocked responder finished");
}

#[test]
fn run_drc_and_run_erc_poll_tasks_and_surface_failure_details() {
    let (url, responder) = spawn_responder("drc-erc-tasks", |server| {
        let start_drc = receive(server)
            .message
            .expect("StartDrcTask Any")
            .to_msg::<StartDrcTask>()
            .expect("StartDrcTask");
        assert!(start_drc.test_schematic_parity);
        assert!(start_drc.require_zones_filled);
        reply(
            server,
            Any::from_msg(&StartTaskResponse {
                token: Some(TaskToken {
                    value: "drc-1".into(),
                }),
            })
            .expect("StartTaskResponse"),
        );

        receive(server)
            .message
            .expect("GetTaskStatus Any")
            .to_msg::<GetTaskStatus>()
            .expect("GetTaskStatus");
        reply(
            server,
            Any::from_msg(&TaskStatusResponse {
                state: TaskState::TsCompleted as i32,
                error_message: String::new(),
            })
            .expect("TaskStatusResponse"),
        );

        let get_drc = receive(server)
            .message
            .expect("GetDrcTaskResult Any")
            .to_msg::<GetDrcTaskResult>()
            .expect("GetDrcTaskResult");
        assert_eq!(get_drc.token.expect("token").value, "drc-1");
        reply(
            server,
            Any::from_msg(&DrcTaskResult {
                violations: Vec::new(),
                ignored_count: 2,
                excluded_count: 1,
            })
            .expect("DrcTaskResult"),
        );

        receive(server)
            .message
            .expect("StartErcTask Any")
            .to_msg::<StartErcTask>()
            .expect("StartErcTask");
        reply(
            server,
            Any::from_msg(&StartTaskResponse {
                token: Some(TaskToken {
                    value: "erc-1".into(),
                }),
            })
            .expect("StartTaskResponse"),
        );

        receive(server)
            .message
            .expect("GetTaskStatus Any")
            .to_msg::<GetTaskStatus>()
            .expect("GetTaskStatus");
        reply(
            server,
            Any::from_msg(&TaskStatusResponse {
                state: TaskState::TsFailed as i32,
                error_message: "unfilled zones".into(),
            })
            .expect("failed TaskStatusResponse"),
        );
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };
    let drc = client
        .run_drc(
            &board,
            DrcTaskOptions {
                report_all_track_errors: false,
                test_schematic_parity: true,
                require_zones_filled: true,
            },
            Duration::from_secs(2),
        )
        .expect("run_drc succeeds");
    assert_eq!(drc.ignored_count, 2);
    assert_eq!(drc.excluded_count, 1);

    let sch = DocumentSpecifier {
        r#type: DocumentType::DoctypeSchematic as i32,
        ..Default::default()
    };
    let err = client
        .run_erc(&sch, Duration::from_secs(2))
        .expect_err("failed ERC task returns error");
    assert!(
        matches!(
            err,
            Error::Task {
                state: TaskState::TsFailed,
                ..
            }
        ),
        "expected Error::Task(TsFailed), got: {err:?}"
    );
    assert!(err.to_string().contains("unfilled zones"), "got: {err}");
    responder.join().expect("responder finished");
}

#[test]
fn item_mutations_surface_structured_item_status_and_deletion_errors() {
    let (url, responder) = spawn_responder("item-errors", |server| {
        receive(server)
            .message
            .expect("CreateItems Any")
            .to_msg::<CreateItems>()
            .expect("CreateItems");
        reply(
            server,
            Any::from_msg(&CreateItemsResponse {
                status: ItemRequestStatus::IrsOk as i32,
                created_items: vec![
                    ItemCreationResult {
                        status: Some(ItemStatus {
                            code: ItemStatusCode::IscOk as i32,
                            error_message: String::new(),
                        }),
                        item: Some(Any::from_msg(&()).expect("ok item Any")),
                    },
                    ItemCreationResult {
                        status: Some(ItemStatus {
                            code: ItemStatusCode::IscInvalidData as i32,
                            error_message: "bad track geometry".into(),
                        }),
                        item: None,
                    },
                ],
                ..Default::default()
            })
            .expect("CreateItemsResponse Any"),
        );

        receive(server)
            .message
            .expect("DeleteItems Any")
            .to_msg::<DeleteItems>()
            .expect("DeleteItems");
        reply(
            server,
            Any::from_msg(&DeleteItemsResponse {
                status: ItemRequestStatus::IrsOk as i32,
                deleted_items: vec![ItemDeletionResult {
                    id: Some(Kiid {
                        value: "uuid-locked".into(),
                    }),
                    status: ItemDeletionStatus::IdsImmutable as i32,
                }],
                ..Default::default()
            })
            .expect("DeleteItemsResponse Any"),
        );
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };

    let create_err = client
        .create_items(
            &board,
            vec![
                Any::from_msg(&()).expect("item 0"),
                Any::from_msg(&()).expect("item 1"),
            ],
            None,
        )
        .expect_err("per-item creation failure returns Error::ItemStatus");
    assert!(
        matches!(
            &create_err,
            Error::ItemStatus {
                operation: "CreateItems",
                index: 1,
                code: ItemStatusCode::IscInvalidData,
                message,
            } if message == "bad track geometry"
        ),
        "expected Error::ItemStatus(IscInvalidData at #1), got: {create_err:?}"
    );

    let delete_err = client
        .delete_items(
            &board,
            vec![Kiid {
                value: "uuid-locked".into(),
            }],
        )
        .expect_err("per-item deletion failure returns Error::ItemDeletion");
    assert!(
        matches!(
            &delete_err,
            Error::ItemDeletion {
                id,
                status: ItemDeletionStatus::IdsImmutable,
            } if id == "uuid-locked"
        ),
        "expected Error::ItemDeletion(IdsImmutable for uuid-locked), got: {delete_err:?}"
    );

    responder.join().expect("responder finished");
}

#[test]
fn request_dynamic_dispatches_verified_command_and_verifies_response_payload() {
    use kicad_ipc_client::proto::{
        DynamicMessage, Error as ProtoError, VerifiedCommand, message_descriptor,
    };
    use prost_reflect::ReflectMessage;

    let (url, responder) = spawn_responder("dynamic-verified", |server| {
        let req = receive(server);
        let any = req.message.expect("GetVersion Any");
        assert_eq!(
            any.type_url,
            "type.googleapis.com/kiapi.common.commands.GetVersion"
        );
        any.to_msg::<GetVersion>().expect("GetVersion payload");
        reply(
            server,
            Any::from_msg(&GetVersionResponse {
                version: Some(KiCadVersion {
                    major: 11,
                    minor: 0,
                    patch: 0,
                    full_version: "11.0.0".into(),
                }),
            })
            .expect("GetVersionResponse Any"),
        );
    });

    let req_msg =
        DynamicMessage::new(message_descriptor("kiapi.common.commands.GetVersion").expect("req"));
    let resp_desc =
        message_descriptor("kiapi.common.commands.GetVersionResponse").expect("resp desc");
    let wrong_desc = message_descriptor("google.protobuf.Empty").expect("empty desc");
    let unverified_msg =
        DynamicMessage::new(message_descriptor("kiapi.common.types.Vector2").expect("Vector2"));

    assert!(matches!(
        VerifiedCommand::new(unverified_msg, wrong_desc.clone()),
        Err(ProtoError::UnverifiedCommand { .. })
    ));
    assert!(matches!(
        VerifiedCommand::new(req_msg.clone(), wrong_desc),
        Err(ProtoError::ResponseTypeMismatch { .. })
    ));

    let command = VerifiedCommand::new(req_msg, resp_desc).expect("verified GetVersion command");
    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let reply = client
        .request_dynamic(&command)
        .expect("dynamic GetVersion succeeds");
    assert_eq!(
        reply.descriptor().full_name(),
        "kiapi.common.commands.GetVersionResponse"
    );
    responder.join().expect("responder finished");
}

#[test]
fn async_tasks_reject_invalid_max_wait_before_sending_start_command() {
    let (url, responder) = spawn_responder("task-invalid-wait", |server| {
        // Expect only a single Ping after all invalid task calls are rejected
        // locally; if any Start*Task reached the server this assertion fails.
        let req = receive(server).message.expect("Ping Any");
        req.to_msg::<Ping>()
            .expect("no Start*Task should be sent before max_wait validation");
        reply(server, Any::from_msg(&()).expect("Empty Any"));
    });

    let mut client =
        Client::connect(&url, "test-client", "", Duration::from_secs(2)).expect("connect");
    let board = DocumentSpecifier {
        r#type: DocumentType::DoctypePcb as i32,
        ..Default::default()
    };
    let sch = DocumentSpecifier {
        r#type: DocumentType::DoctypeSchematic as i32,
        ..Default::default()
    };

    for invalid in [Duration::ZERO, Duration::MAX] {
        assert!(matches!(
            client.refill_zones(&board, Vec::new(), invalid),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            client.run_drc(&board, DrcTaskOptions::default(), invalid),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            client.run_erc(&sch, invalid),
            Err(Error::InvalidArgument(_))
        ));
    }

    client.ping().expect("socket remains usable for Ping");
    responder.join().expect("responder finished");
}

// SPDX-License-Identifier: GPL-2.0-only
//! A cursor belongs to one uninterrupted desktop/worker lifetime. Readers
//! keep their own position, so starting a test never resets another reader.
use super::{Access, Call, now};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;

const CAPACITY: usize = 512;
const PAGE: usize = 64;

pub(super) struct PendingRead {
    call: Call,
    token: String,
    deadline: Instant,
}

pub(super) struct Journal {
    epoch: Uuid,
    tail: u64,
    evicted_through: u64,
    rows: VecDeque<Value>,
}

impl Access {
    // The pipe serves one call at a time. A read-only buffer query (no values)
    // gets a tagged reply through the worker's normal FIFO, after earlier
    // stdout / mpsc events. Keep processing desktop frames while it travels.
    pub(super) fn start_test_read(&mut self, call: Call, enqueue: impl FnOnce(&Value) -> bool) {
        let token = Uuid::new_v4().to_string();
        let queued = enqueue(&json!({"protocol":"airdrop","request":token}));
        self.test_read = Some(PendingRead {
            call, token, deadline: Instant::now() + Duration::from_secs(2),
        });
        if !queued {
            self.finish_test_read(true, false);
        }
    }

    pub(in crate::live) fn poll_test_read(
        &mut self, frame: Option<&Value>, busy: bool, events: &broadcast::Receiver<Value>,
    ) {
        let Some(pending) = self.test_read.as_ref() else { return };
        if pending.call.1.is_closed() {
            self.test_read = None;
            return;
        }
        let air = frame.filter(|v| v["protocol"] == "airdrop");
        let restarted = air.is_some_and(|v| matches!(v["event"].as_str(),
                                                     Some("protocol.started" | "protocol.stopped")));
        let ack = air.is_some_and(|v| v["event"] == "protocol.event"
            && v["data"]["event"] == "buffer-status"
            && v["data"]["request"].as_str() == Some(pending.token.as_str()));
        let expired = Instant::now() >= pending.deadline;
        if ack || restarted || expired {
            self.finish_test_read(busy, ack && !expired && events.is_empty());
        }
    }

    pub(super) fn test_event_gap(&mut self) {
        // A lost offer may precede the pending buffer reply. Invalidate the
        // epoch first so existing cursors see a gap, then retire the token.
        self.test_events = None;
        self.finish_test_read(true, false);
    }

    fn finish_test_read(&mut self, busy: bool, caught_up: bool) {
        let Some(PendingRead { call: (req, reply), .. }) = self.test_read.take() else { return };
        let result = self.read_test_events(&req["arguments"], busy, caught_up)
            .unwrap_or_else(|error| json!({"error":error}));
        let _ = reply.send(result);
    }

    pub(in crate::live) fn record_test_event(&mut self, frame: &Value) {
        let Some(journal) = &mut self.test_events else { return };
        if frame["protocol"] != "airdrop" {
            return;
        }
        match frame["event"].as_str() {
            // The worker numbers requests from r1 again after a restart.
            Some("protocol.started" | "protocol.stopped") => self.test_events = None,
            Some("protocol.event") => {
                let Some(mut row) = project(&frame["data"]) else { return };
                let observed = now();
                // A sample supersedes only earlier progress for this request.
                // Append with a fresh sequence so even readers that already saw
                // the previous progress can observe the update. Preserve order
                // across interleaved requests and never rewrite terminal events.
                if row["event"] == "incoming" {
                    if let Some(i) = journal.rows.iter().rposition(|old| {
                        old["event"] == "incoming" && old["request"] == row["request"]
                    }) {
                        row["started_ms"] = journal.rows.remove(i).unwrap()["started_ms"].clone();
                    } else if row["done"] == 0 {
                        row["started_ms"] = json!(observed);
                    }
                }
                journal.tail += 1;
                row["seq"] = json!(journal.tail);
                row["unix_ms"] = json!(observed);
                if journal.rows.len() == CAPACITY {
                    let old = journal.rows.pop_front().unwrap();
                    journal.evicted_through = old["seq"].as_u64().unwrap();
                }
                journal.rows.push_back(row);
            }
            _ => {}
        }
    }

    fn read_test_events(
        &mut self, args: &Value, busy: bool, caught_up: bool,
    ) -> Result<Value, &'static str> {
        let cursor = args["cursor"].as_str().filter(|s| s.len() <= 57)
            .ok_or("invalid_test_cursor")?;
        // Older clients only consult busy before sending.
        let busy = busy || !caught_up;
        let gap = || json!({"schema":1, "gap":true, "busy":busy, "caught_up":caught_up,
                            "cursor":null, "more":false, "events":[]});
        let (journal, after) = if cursor.is_empty() {
            // Do not collect until the first reader explicitly marks a start.
            let j = self.test_events.get_or_insert_with(|| Journal {
                epoch: Uuid::new_v4(), tail: 0, evicted_through: 0, rows: VecDeque::new(),
            });
            (&*j, j.tail)
        } else {
            let (epoch, seq) = cursor.split_once(':').ok_or("invalid_test_cursor")?;
            let epoch = Uuid::parse_str(epoch).map_err(|_| "invalid_test_cursor")?;
            let seq = seq.parse::<u64>().map_err(|_| "invalid_test_cursor")?;
            let Some(j) = &self.test_events else { return Ok(gap()) };
            if epoch != j.epoch || seq > j.tail || seq < j.evicted_through {
                return Ok(gap());
            }
            (j, seq)
        };
        // Sequence numbers are ordered but may be sparse after coalescing.
        let offset = journal.rows.partition_point(|row| row["seq"].as_u64().unwrap() <= after);
        let rows: Vec<_> = journal.rows.iter().skip(offset).take(PAGE).collect();
        let next = rows.last().map_or(after, |row| row["seq"].as_u64().unwrap());
        Ok(json!({"schema":1, "gap":false, "busy":busy, "caught_up":caught_up, "events":rows,
                  "cursor":format!("{}:{next}", journal.epoch), "more":next < journal.tail}))
    }
}

// Older workers sent just a diagnostic. Never let that text override a
// structured failure, or pass arbitrary worker fields through to MCP.
fn failure_kind(data: &Value) -> &'static str {
    match data.get("failure_kind") {
        Some(value) => match value.as_str() {
            Some("cancelled") => "cancelled",
            Some("timeout") => "timeout",
            Some("busy") => "busy",
            Some("connection") => "connection",
            Some("invalid") => "invalid",
            Some("limit") => "limit",
            Some("storage") => "storage",
            _ => "unknown",
        },
        None => match data["reason"].as_str() {
            Some("cancelled") => "cancelled",
            Some("nothing arrived" | "timed out") => "timeout",
            Some("connection lost before upload" | "connection closed before upload") => "connection",
            Some(reason) if reason.contains("request body read timed out") => "timeout",
            _ => "unknown",
        },
    }
}

// Project only locally generated request numbers, fixed labels and typed
// scalars. Never copy an event object, error text, paths or peer metadata.
fn project(data: &Value) -> Option<Value> {
    let request = data["id"].as_str()?.strip_prefix('r')?.parse::<u64>().ok()?;
    let kind = match data["event"].as_str()? {
        "asked" => "asked",
        "answered" => match data["how"].as_str()? {
            "accepted" => "accepted",
            "declined" => "declined",
            "left" => "left",
            "expired" => "expired",
            _ => return None,
        },
        "incoming" => "incoming",
        "stored" => "stored",
        "lost" => {
            let failure = failure_kind(data);
            let event = match failure {
                "cancelled" | "timeout" => failure,
                _ => "lost",
            };
            return Some(json!({"request":request, "event":event, "failure_kind":failure,
                               "retryable":matches!(failure, "timeout" | "connection" | "busy")}));
        }
        _ => return None,
    };
    let mut row = json!({"request":request,"event":kind});
    match kind {
        "asked" => {
            row["total"] = json!(data["total"].as_u64());
            row["files"] = json!(data["files"].as_array().map(Vec::len));
            row["links"] = json!(data["links"].as_u64());
        }
        "incoming" => {
            row["done"] = json!(data["done"].as_u64());
            row["total"] = json!(data["total"].as_u64());
        }
        "stored" => {
            row["payload_kind"] = json!(data["payload_kind"].as_str().filter(|k| matches!(*k, "inline" | "upload")));
            row["bytes"] = json!(data["bytes"].as_u64());
            row["receive_ms"] = json!(data["receive_ms"].as_u64());
            row["ack_sent"] = json!(data["ack_sent"].as_bool());
        }
        _ => {}
    }
    Some(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(access: &mut Access, cursor: &Value) -> Value {
        access.read_test_events(&json!({"cursor":cursor}), false, true).unwrap()
    }

    fn emit(access: &mut Access, data: Value) {
        access.record_test_event(&json!({"protocol":"airdrop","event":"protocol.event","data":data}));
    }

    fn pending(a: &mut Access, cursor: &Value) -> (tokio::sync::oneshot::Receiver<Value>, Value) {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let mut token = Value::Null;
        a.start_test_read((json!({"arguments":{"cursor":cursor}}), reply), |params| {
            assert!(params.get("values").is_none());
            assert_eq!(params["protocol"], "airdrop");
            token = params["request"].clone();
            true
        });
        assert!(token.is_string());
        (rx, json!({"protocol":"airdrop","event":"protocol.event",
                    "data":{"event":"buffer-status","request":token}}))
    }

    #[test]
    fn idle_requires_matching_worker_reply_and_a_drained_desktop_queue() {
        let mut a = Access::default();
        let (tx, mut rx) = broadcast::channel(2);
        let start = read(&mut a, &json!(""));
        let (mut reply, ack) = pending(&mut a, &start["cursor"]);
        let mut unrelated = ack.clone();
        unrelated["data"]["request"] = json!("other-reader");
        a.poll_test_read(Some(&unrelated), false, &rx);
        assert!(reply.try_recv().is_err());
        // This earlier offer was still in the worker pipe at query time.
        emit(&mut a, json!({"event":"asked","id":"r7"}));
        a.poll_test_read(Some(&ack), true, &rx);
        let active = reply.try_recv().unwrap();
        assert_eq!(active["caught_up"], true);
        assert_eq!(active["busy"], true);
        assert_eq!(active["events"][0]["request"], 7);

        let (mut reply, ack) = pending(&mut a, &active["cursor"]);
        tx.send(json!({"protocol":"airdrop","event":"protocol.stopped"})).unwrap();
        a.poll_test_read(Some(&ack), false, &rx);
        let behind = reply.try_recv().unwrap();
        assert_eq!(behind["busy"], true);
        assert_eq!(behind["caught_up"], false);
        let (mut reply, _) = pending(&mut a, &behind["cursor"]);
        let stopped = rx.try_recv().unwrap();
        a.record_test_event(&stopped);
        a.poll_test_read(Some(&stopped), false, &rx);
        assert_eq!(reply.try_recv().unwrap()["gap"], true);

        let (mut reply, ack) = pending(&mut a, &json!(""));
        a.poll_test_read(Some(&ack), false, &rx);
        let fresh = reply.try_recv().unwrap();
        assert_eq!(fresh["busy"], false);
        assert_eq!(fresh["caught_up"], true);
    }

    #[test]
    fn lag_retires_pending_read_before_a_late_ack_can_signal_idle() {
        let mut a = Access::default();
        let (tx, mut rx) = broadcast::channel(1);
        let (mut reply, ack) = pending(&mut a, &json!(""));
        tx.send(json!({"protocol":"airdrop","event":"protocol.event",
                       "data":{"event":"asked","id":"r7"}})).unwrap();
        tx.send(ack).unwrap();
        assert!(matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Lagged(1))));
        a.test_event_gap();
        let behind = reply.try_recv().unwrap();
        assert_eq!(behind["busy"], true);
        assert_eq!(behind["caught_up"], false);
        assert!(a.test_read.is_none());

        // Even with the queue drained, the old ack cannot complete a new read.
        let (mut next, current) = pending(&mut a, &behind["cursor"]);
        let stale = rx.try_recv().unwrap();
        a.poll_test_read(Some(&stale), false, &rx);
        assert!(next.try_recv().is_err());
        a.poll_test_read(Some(&current), false, &rx);
        assert_eq!(next.try_recv().unwrap()["caught_up"], true);
    }

    #[test]
    fn lag_invalidates_existing_cursor_before_finishing_the_read() {
        let mut a = Access::default();
        let start = read(&mut a, &json!(""));
        let (mut reply, _) = pending(&mut a, &start["cursor"]);
        a.test_event_gap();
        let result = reply.try_recv().unwrap();
        assert_eq!(result["gap"], true);
        assert_eq!(result["busy"], true);
        assert_eq!(result["caught_up"], false);
        assert!(result["cursor"].is_null());
        assert!(a.test_events.is_none() && a.test_read.is_none());
    }

    #[test]
    fn unavailable_worker_timeout_and_revoke_never_signal_idle() {
        let mut a = Access::default();
        let (_tx, rx) = broadcast::channel(1);
        let (reply, mut result) = tokio::sync::oneshot::channel();
        a.start_test_read((json!({"arguments":{"cursor":""}}), reply), |_| false);
        assert_eq!(result.try_recv().unwrap()["busy"], true);
        let (mut reply, _) = pending(&mut a, &json!(""));
        a.test_read.as_mut().unwrap().deadline = Instant::now();
        a.poll_test_read(None, false, &rx);
        assert_eq!(reply.try_recv().unwrap()["caught_up"], false);
        let (mut reply, ack) = pending(&mut a, &json!(""));
        a.configure(&mut Default::default(), false, false);
        a.poll_test_read(Some(&ack), false, &rx);
        assert!(reply.try_recv().is_err());
        assert!(a.test_read.is_none() && a.test_events.is_none());
    }

    #[test]
    fn only_known_transient_failures_are_retry_candidates() {
        for (kind, event, retry) in [
            ("timeout", "timeout", true), ("connection", "lost", true), ("busy", "lost", true),
            ("cancelled", "cancelled", false), ("storage", "lost", false),
            ("limit", "lost", false), ("invalid", "lost", false), ("unknown", "lost", false),
        ] {
            let row = project(&json!({"event":"lost","id":"r1","failure_kind":kind,
                                     "reason":"request body read timed out","retryable":!retry})).unwrap();
            assert_eq!(row, json!({"event":event,"request":1,"failure_kind":kind,"retryable":retry}));
        }
        let old = project(&json!({"event":"lost","id":"r1","reason":"timed out"})).unwrap();
        assert_eq!(old["event"], "timeout");
        let unknown = project(&json!({"event":"lost","id":"r1","failure_kind":"private",
                                     "reason":"timed out","retryable":true})).unwrap();
        assert_eq!(unknown["failure_kind"], "unknown");
        assert_eq!(unknown["retryable"], false);
        for kind in ["inline", "upload", "private"] {
            let row = project(&json!({"event":"stored","id":"r1","payload_kind":kind})).unwrap();
            if kind == "private" { assert!(row["payload_kind"].is_null()); }
            else { assert_eq!(row["payload_kind"], kind); }
        }
    }

    #[test]
    fn readers_are_independent_and_terminals_keep_their_request() {
        let mut a = Access::default();
        emit(&mut a, json!({"event":"asked","id":"r1"}));
        assert!(a.test_events.is_none());
        let start = read(&mut a, &json!(""));
        emit(&mut a, json!({"event":"asked","id":"r2","total":10,"files":[{"name":"private"}]}));
        let second = read(&mut a, &json!(""));
        emit(&mut a, json!({"event":"answered","id":"r2","how":"accepted"}));
        emit(&mut a, json!({"event":"asked","id":"r3","sender":"private"}));
        emit(&mut a, json!({"event":"lost","id":"r3","reason":"private"}));
        emit(&mut a, json!({"event":"stored","id":"r2","bytes":10,"receive_ms":9,"ack_sent":false,
                            "names":["private"],"peer":"private","address":"private"}));
        let page = read(&mut a, &start["cursor"]);
        assert_eq!(page, read(&mut a, &start["cursor"]));
        assert_eq!(page["events"][0]["files"], 1);
        assert_eq!(page["events"][3]["request"], 3);
        assert_eq!(page["events"][3]["event"], "lost");
        let saved = &page["events"][4];
        assert_eq!(saved["request"], 2);
        assert_eq!(saved["bytes"], 10);
        assert_eq!(saved["receive_ms"], 9);
        assert_eq!(saved["ack_sent"], false);
        assert!(!page.to_string().contains("private"));
        assert_eq!(read(&mut a, &second["cursor"])["events"][0]["seq"], 2);
        assert_eq!(read(&mut a, &page["cursor"])["events"], json!([]));
    }

    #[test]
    fn long_interleaved_uploads_keep_terminals_and_refresh_progress_for_live_readers() {
        let mut a = Access::default();
        let start = read(&mut a, &json!(""));
        emit(&mut a, json!({"event":"asked","id":"r1"}));
        emit(&mut a, json!({"event":"asked","id":"r2"}));
        emit(&mut a, json!({"event":"incoming","id":"r1","done":0}));
        let live = read(&mut a, &start["cursor"]);
        for n in 1..=1024 {
            emit(&mut a, json!({"event":"incoming","id":"r1","done":n}));
            emit(&mut a, json!({"event":"incoming","id":"r2","done":n+1}));
        }
        let updates = read(&mut a, &live["cursor"]);
        assert_eq!(updates["events"].as_array().unwrap().len(), 2);
        let started = &live["events"][2]["unix_ms"];
        assert!(started.is_u64());
        assert_eq!(updates["events"][0]["started_ms"], *started);
        assert!(updates["events"][1]["started_ms"].is_null());
        assert_eq!(updates["events"][0]["done"], 1024);
        assert_eq!(updates["events"][1]["done"], 1025);
        emit(&mut a, json!({"event":"stored","id":"r1","bytes":1024,"ack_sent":true}));
        emit(&mut a, json!({"event":"lost","id":"r2"}));
        let all = read(&mut a, &start["cursor"]);
        assert_eq!(all["gap"], false);
        assert_eq!(all["events"].as_array().unwrap().len(), 6);
        assert_eq!(all["events"][0]["event"], "asked");
        let end = read(&mut a, &updates["cursor"]);
        assert_eq!(end["events"][0]["ack_sent"], true);
        assert_eq!(end["events"][1]["event"], "lost");
        assert_eq!(end["cursor"], all["cursor"]);
    }

    #[test]
    fn pages_and_gaps_are_explicit() {
        let mut a = Access::default();
        let start = read(&mut a, &json!(""));
        for n in 1..=CAPACITY {
            emit(&mut a, json!({"event":"lost","id":format!("r{n}")}));
        }
        let first = read(&mut a, &start["cursor"]);
        assert_eq!(first["more"], true);
        assert_eq!(first["events"].as_array().unwrap().len(), PAGE);
        emit(&mut a, json!({"event":"stored","id":"r999"}));
        let stale = read(&mut a, &start["cursor"]);
        assert_eq!(stale["gap"], true);
        assert!(stale["cursor"].is_null());
        let mut page = first;
        let mut seen = PAGE;
        while page["more"] == true {
            page = read(&mut a, &page["cursor"]);
            for row in page["events"].as_array().unwrap() {
                seen += 1;
                assert_eq!(row["seq"], seen as u64);
            }
        }
        assert_eq!(seen, CAPACITY + 1);
        assert_eq!(page["events"][0]["event"], "stored");
        assert!(page["events"][0]["receive_ms"].is_null());
        assert!((page.to_string().len() as u64) < nekodrop_mcp::LIMIT);
    }

    #[test]
    fn reject_bad_cursors_and_invalidate_on_restart_and_revoke() {
        let mut a = Access::default();
        for cursor in [json!(null), json!(42), json!("bad"), json!("x".repeat(58))] {
            assert!(a.read_test_events(&json!({"cursor":cursor}), false, true).is_err());
        }
        let start = read(&mut a, &json!(""));
        a.record_test_event(&json!({"protocol":"localsend","event":"protocol.started"}));
        assert_eq!(read(&mut a, &start["cursor"])["gap"], false);
        a.record_test_event(&json!({"protocol":"airdrop","event":"protocol.stopped"}));
        let new = read(&mut a, &json!(""));
        assert_eq!(read(&mut a, &start["cursor"])["gap"], true);
        a.configure(&mut Default::default(), false, false);
        assert_eq!(read(&mut a, &new["cursor"])["gap"], true);
    }

    #[test]
    fn reject_untrusted_fields() {
        assert!(project(&json!({"event":"stored","id":"private"})).is_none());
        assert!(project(&json!({"event":"answered","id":"r1","how":"private"})).is_none());
        let row = project(&json!({"event":"stored","id":"r1","bytes":"private","ack_sent":"private"})).unwrap();
        assert!(!row.to_string().contains("private"));
        assert_eq!(project(&json!({"event":"lost","id":"r2","reason":"cancelled"})).unwrap()["event"], "cancelled");
        assert_eq!(project(&json!({"event":"lost","id":"r2","reason":"request body read timed out"})).unwrap()["event"], "timeout");
    }
}

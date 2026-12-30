//! Coalesce adjacent, already queued text pushes or delivery receipts. Keep one lookahead
//! command at the front of the mailbox when the run ends.
use super::*;

pub(super) const LIMIT: usize = 16;
const FRAME_BYTES: usize = 256 * 1024;

pub(super) type Receipt = (u64, i32, u64, u64);

enum Item {
    Text(PushMessageRequest),
    Delivered(Receipt),
}

fn classify(data: &[u8]) -> Option<Item> {
    let push = decode_message::<PushMessageRequest>(data).ok()?;
    if push.deleted
        || push.server_message_id == 0
        || push.channel_id == 0
        || !push.topic.is_empty()
        || State::push_message_to_status_sync_item(&push).is_some()
    {
        return None;
    }
    if let Some(receipt) = State::push_message_to_delivery_receipt(&push) {
        return (push.message_type == ContentMessageType::System.as_u32()
            && receipt.0 == push.channel_id
            && receipt.1 == i32::from(push.channel_type)
            && receipt.2 == push.server_message_id)
            .then_some(Item::Delivered(receipt));
    }
    (push.message_type == ContentMessageType::Text.as_u32()).then_some(Item::Text(push))
}

pub(super) async fn next(
    pending: &mut Option<Command>,
    rx: &mut mpsc::Receiver<Command>,
) -> Option<Command> {
    match pending.take() {
        Some(cmd) => Some(cmd),
        None => rx.recv().await,
    }
}

impl State {
    pub(super) async fn apply_delivery_receipts(&mut self, receipts: &[Receipt]) {
        for chunk in receipts.chunks(LIMIT) {
            let timing = actor_timing::step(actor_timing::Work::Receipt);
            let rows = chunk.iter().map(|&(_, _, id, at)| (id, at)).collect();
            let ids = match self.storage.mark_delivery_batch(rows).await {
                Ok(ids) => {
                    if timing.is_some() && ids.len() > 1 {
                        eprintln!("receipt_batch {}", ids.len());
                    }
                    ids
                }
                Err(_) if chunk.len() > 1 => {
                    // A failed transaction publishes no IDs. Retry in order so
                    // one bad receipt cannot suppress the rest of the batch.
                    let mut ids = Vec::with_capacity(chunk.len());
                    for &(_, _, id, at) in chunk {
                        ids.push(
                            self.storage
                                .mark_delivery_batch(vec![(id, at)])
                                .await
                                .ok()
                                .and_then(|mut result| result.pop().flatten()),
                        );
                    }
                    ids
                }
                Err(_) => continue,
            };
            drop(timing);
            self.emit_delivery_receipts(chunk, ids);
        }
    }

    pub(super) fn emit_delivery_receipts(&mut self, chunk: &[Receipt], ids: Vec<Option<u64>>) {
        debug_assert_eq!(chunk.len(), ids.len());
        for (&(channel_id, channel_type, server_message_id, delivered_at), id) in
            chunk.iter().zip(ids)
        {
            let Some(message_id) = id else { continue };
            self.pending_events.push(SdkEvent::MessageDelivered {
                channel_id,
                channel_type,
                message_id,
                server_message_id,
                delivered_at,
            });
            if inbound_logs_enabled() {
                eprintln!("[SDK.delivered] message_delivered: channel_id={} message_id={} server_message_id={} delivered_at={}",
                        channel_id,message_id,server_message_id,delivered_at);
            }
        }
    }

    pub(super) async fn queued_inbound(
        &mut self,
        epoch: u64,
        biz_type: u8,
        data: Vec<u8>,
        pending: &mut Option<Command>,
        rx: &mut mpsc::Receiver<Command>,
    ) -> Result<usize> {
        let eligible = self.inbound_epoch == epoch
            && self.current_uid.is_some()
            && self.session_state == SessionState::Authenticated
            && !self.skip_inbound_materialization_for_load_testing
            && biz_type == MessageType::PushMessageRequest as u8
            && data.len() <= FRAME_BYTES
            && !rx.is_empty()
            && pending.is_none()
            && !inbound_logs_enabled()
            && !realtime_trace_enabled();
        let Some(first) = eligible.then(|| classify(&data)).flatten() else {
            return self
                .handle_inbound_frame_at_epoch(epoch, biz_type, data)
                .await;
        };
        let mut items = Vec::new();
        let mut receipts = Vec::new();
        let key = match first {
            Item::Text(push) => {
                let key = (push.channel_id, push.channel_type);
                items.push(Self::push_message_to_sync_item(push));
                Some(key)
            }
            Item::Delivered(r) => {
                receipts.push(r);
                None
            }
        };
        let mut bytes = data.len();
        while items.len() + receipts.len() < LIMIT {
            let Ok(cmd) = rx.try_recv() else {
                break;
            };
            if let Command::InboundFrame {
                epoch: e,
                biz_type: b,
                data: frame,
            } = &cmd
            {
                if *e == epoch && *b == biz_type && frame.len() <= FRAME_BYTES - bytes {
                    match classify(frame) {
                        Some(Item::Text(push))
                            if receipts.is_empty()
                                && key == Some((push.channel_id, push.channel_type)) =>
                        {
                            bytes += frame.len();
                            items.push(Self::push_message_to_sync_item(push));
                            continue;
                        }
                        Some(Item::Delivered(r))
                            if key.is_none()
                                || key.map(|(id, ty)| (id, i32::from(ty))) == Some((r.0, r.1)) =>
                        {
                            bytes += frame.len();
                            receipts.push(r);
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            *pending = Some(cmd);
            break;
        }
        if items.is_empty() {
            self.apply_delivery_receipts(&receipts).await;
            return Ok(0);
        }
        self.enqueue_with_receipts("message".to_string(), None, items, true, receipts)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn text_then_receipts_stop_before_next_text_and_dedupe_replay() {
        let (mut state, dir) = crate::tests::new_seeded_state("mixed-receipts").await;
        state.session_state = SessionState::Authenticated;
        let epoch = state.inbound_epoch;
        let biz_type = MessageType::PushMessageRequest as u8;
        let frame = |id: u64, delivered: bool| {
            let (kind, payload) = if delivered {
                let receipt =
                    privchat_protocol::notification::MessageDeliveryReceiptNotification::new(
                        101, 2, id, 20, 77,
                    );
                (
                    ContentMessageType::System,
                    serde_json::to_vec(&receipt).unwrap(),
                )
            } else {
                (ContentMessageType::Text, br#"{"content":"hello"}"#.to_vec())
            };
            privchat_protocol::encode_message(&PushMessageRequest {
                server_message_id: id,
                message_seq: id as u32,
                channel_id: 101,
                channel_type: 2,
                from_uid: 20001,
                message_type: kind.as_u32(),
                payload,
                ..Default::default()
            })
            .unwrap()
        };
        for expected in [1, 0] {
            let (tx, mut rx) = mpsc::channel(4);
            for data in [frame(81, true), frame(81, true), frame(82, false)] {
                tx.try_send(Command::InboundFrame {
                    epoch,
                    biz_type,
                    data,
                })
                .ok()
                .unwrap();
            }
            let mut pending = None;
            assert_eq!(
                state
                    .queued_inbound(epoch, biz_type, frame(81, false), &mut pending, &mut rx)
                    .await
                    .unwrap(),
                expected
            );
            assert!(
                matches!(pending, Some(Command::InboundFrame { data, .. }) if data == frame(82, false))
            );
            assert_eq!(
                state
                    .pending_events
                    .iter()
                    .filter(|e| matches!(
                        e,
                        SdkEvent::MessageDelivered {
                            server_message_id: 81,
                            ..
                        }
                    ))
                    .count(),
                1
            );
        }
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn adjacent_receipts_emit_committed_first_ack_in_order_before_disconnect() {
        let (mut state, dir) = crate::tests::new_seeded_state("receipt-batch").await;
        state.session_state = SessionState::Authenticated;
        let epoch = state.inbound_epoch;
        for id in [91, 92] {
            let local = state
                .storage
                .create_local_message(
                    id,
                    NewMessage {
                        channel_id: 10,
                        channel_type: 1,
                        from_uid: 10001,
                        message_type: 1,
                        content: "test".to_owned(),
                        searchable_word: "test".to_owned(),
                        setting: 0,
                        extra: "{}".to_owned(),
                        mime_type: None,
                        media_downloaded: false,
                        thumb_status: 0,
                    },
                )
                .await
                .unwrap();
            state
                .storage
                .mark_message_sent(local, id + 1000, 1)
                .await
                .unwrap();
        }
        let frame = |id, at| {
            let receipt = privchat_protocol::notification::MessageDeliveryReceiptNotification::new(
                10, 1, id, 20, at,
            );
            privchat_protocol::encode_message(&PushMessageRequest {
                server_message_id: id,
                channel_id: 10,
                channel_type: 1,
                message_type: ContentMessageType::System.as_u32(),
                payload: serde_json::to_vec(&receipt).unwrap(),
                ..Default::default()
            })
            .unwrap()
        };
        let biz_type = MessageType::PushMessageRequest as u8;
        let (tx, mut rx) = mpsc::channel(8);
        for (id, at) in [(1091, 3), (9999, 6), (1092, 10)] {
            tx.try_send(Command::InboundFrame {
                epoch,
                biz_type,
                data: frame(id, at),
            })
            .ok()
            .unwrap();
        }
        tx.try_send(Command::InboundDisconnected { epoch })
            .ok()
            .unwrap();
        let mut pending = None;
        assert_eq!(
            state
                .queued_inbound(epoch, biz_type, frame(1091, 8), &mut pending, &mut rx)
                .await
                .unwrap(),
            0
        );
        assert!(matches!(pending, Some(Command::InboundDisconnected { .. })));
        let events: Vec<_> = state
            .pending_events
            .iter()
            .filter_map(|e| match e {
                SdkEvent::MessageDelivered {
                    server_message_id,
                    delivered_at,
                    ..
                } => Some((*server_message_id, *delivered_at)),
                _ => None,
            })
            .collect();
        assert_eq!(events, [(1091, 8), (1092, 10)]);
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn adjacent_pushes_keep_control_frame_and_later_epoch_in_order() {
        let (mut state, dir) = crate::tests::new_seeded_state("adjacent-text").await;
        state.session_state = SessionState::Authenticated;
        let epoch = state.inbound_epoch;
        let biz_type = MessageType::PushMessageRequest as u8;
        let frame = |id: u64| {
            privchat_protocol::encode_message(&PushMessageRequest {
                server_message_id: id,
                message_seq: id as u32,
                channel_id: 101,
                channel_type: 2,
                message_type: ContentMessageType::Text.as_u32(),
                from_uid: 20001,
                payload: br#"{"content":"hello"}"#.to_vec(),
                ..Default::default()
            })
            .unwrap()
        };
        let (tx, mut rx) = mpsc::channel(8);
        for id in [2, 2, 3] {
            tx.try_send(Command::InboundFrame {
                epoch,
                biz_type,
                data: frame(id),
            })
            .ok()
            .unwrap();
        }
        tx.try_send(Command::InboundDisconnected { epoch })
            .ok()
            .unwrap();
        tx.try_send(Command::InboundFrame {
            epoch: epoch + 1,
            biz_type,
            data: frame(4),
        })
        .ok()
        .unwrap();
        let mut pending = None;
        let applied = state
            .queued_inbound(epoch, biz_type, frame(1), &mut pending, &mut rx)
            .await
            .unwrap();
        assert_eq!(applied, 3);
        assert_eq!(
            state
                .storage
                .get_channel_by_id(101)
                .await
                .unwrap()
                .unwrap()
                .unread_count,
            3
        );
        assert_eq!(
            state
                .last_sync_entity_events
                .iter()
                .filter(|e| matches!(e, SdkEvent::TimelineUpdated { .. }))
                .count(),
            3
        );
        assert!(
            matches!(next(&mut pending,&mut rx).await,Some(Command::InboundDisconnected {epoch:e}) if e==epoch)
        );
        assert!(
            matches!(next(&mut pending,&mut rx).await,Some(Command::InboundFrame {epoch:e,..}) if e==epoch+1)
        );
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }
}

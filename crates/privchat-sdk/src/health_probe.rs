//! The session actor must keep servicing foreground RPCs while a pong is late.
use super::{
    decode_message, encode_message, Bytes, MessageType, PingRequest, PongResponse, RequestOptions,
    TransportClient, TransportError,
};
use std::{
    future::Future,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{task::JoinSet, time::timeout};

const BUDGET: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Probe {
    Alive,
    Timeout,
    Lost,
}

async fn once(transport: &TransportClient) -> Probe {
    if !transport.is_connected().await {
        return Probe::Lost;
    }
    let Ok(payload) = encode_message(&PingRequest {
        timestamp: chrono::Utc::now().timestamp_millis(),
    }) else {
        return Probe::Lost;
    };
    let options = RequestOptions::new()
        .biz_type(MessageType::PingRequest as u8)
        .timeout(BUDGET);
    match transport
        .request_with_options(Bytes::from(payload), options)
        .await
    {
        Ok(raw) => {
            if let Err(e) = decode_message::<PongResponse>(&raw) {
                // Preserve the existing transport liveness semantics.
                eprintln!("[SDK.actor] monitor: decode pong failed: {e}");
            }
            Probe::Alive
        }
        Err(TransportError::Timeout { .. }) => Probe::Timeout,
        Err(e) => {
            eprintln!("[SDK.actor] monitor: ping request failed: {e}");
            Probe::Lost
        }
    }
}

// Bound the send queue too. msgtrans's own response timer starts after write.
async fn attempt(f: impl Future<Output = Probe>) -> Probe {
    timeout(BUDGET, f).await.unwrap_or(Probe::Timeout)
}

pub(super) async fn explicit(transport: Option<&TransportClient>) -> bool {
    match transport {
        Some(t) => attempt(once(t)).await == Probe::Alive,
        None => false,
    }
}

async fn monitor<F: Future<Output = Probe>>(mut ping: impl FnMut() -> F) -> bool {
    match attempt(ping()).await {
        Probe::Alive => true,
        Probe::Lost => false,
        Probe::Timeout => {
            // A fresh request ID distinguishes the retry from a late first pong.
            let second = attempt(ping()).await;
            eprintln!("[SDK.actor] monitor: ping timed out, confirmation={second:?}");
            second == Probe::Alive
        }
    }
}

pub(super) struct Report<T = TransportClient> {
    epoch: u64,
    target: Option<Weak<T>>,
    alive: bool,
}

impl<T> Report<T> {
    pub(super) fn lost(&self, epoch: u64, current: Option<&Arc<T>>) -> bool {
        !self.alive
            && self.epoch == epoch
            && match (&self.target, current) {
                (Some(target), Some(now)) => target.ptr_eq(&Arc::downgrade(now)),
                (None, None) => true,
                _ => false,
            }
    }
}

pub(super) fn schedule(
    tasks: &mut JoinSet<Report>,
    epoch: u64,
    transport: Option<&Arc<TransportClient>>,
) {
    // Completed but not yet consumed also counts as in flight. Dropping the
    // actor drops the JoinSet and cancels a pending request.
    if !tasks.is_empty() {
        return;
    }
    let transport = transport.cloned();
    tasks.spawn(async move {
        let target = transport.as_ref().map(Arc::downgrade);
        let alive = match transport.as_deref() {
            Some(t) => monitor(|| once(t)).await,
            None => false,
        };
        Report {
            epoch,
            target,
            alive,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_timeout_gets_one_confirmation() {
        for (first, second, expected, attempts) in [
            (Probe::Alive, Probe::Lost, true, 1),
            (Probe::Lost, Probe::Alive, false, 1),
            (Probe::Timeout, Probe::Alive, true, 2),
            (Probe::Timeout, Probe::Lost, false, 2),
            (Probe::Timeout, Probe::Timeout, false, 2),
        ] {
            let mut results = [first, second].into_iter();
            let alive = monitor(|| std::future::ready(results.next().unwrap())).await;
            assert_eq!((alive, 2 - results.len()), (expected, attempts));
        }
    }

    #[test]
    fn late_failure_cannot_retire_a_new_session_or_transport() {
        let old = Arc::new(1);
        let new = Arc::new(1);
        let report = Report {
            epoch: 7,
            target: Some(Arc::downgrade(&old)),
            alive: false,
        };
        assert!(report.lost(7, Some(&old)));
        assert!(!report.lost(8, Some(&old)));
        assert!(!report.lost(7, Some(&new)));
        assert!(!report.lost(7, None));
        drop(old);
        assert!(!report.lost(7, Some(&new)));
    }

    #[tokio::test]
    async fn no_overlapping_health_ticks() {
        let mut tasks = JoinSet::new();
        schedule(&mut tasks, 1, None);
        tokio::task::yield_now().await;
        schedule(&mut tasks, 2, None);
        assert_eq!(tasks.len(), 1);
        let report = tasks.join_next().await.unwrap().unwrap();
        assert!(report.lost(1, None));
        assert!(!report.lost(2, None));
    }

    #[tokio::test]
    async fn slow_ping_does_not_block_foreground_or_accept_a_stale_pong() {
        use msgtrans::{Packet, Responder, SessionHandler, SessionId, SessionSender};
        struct Peer(tokio::sync::mpsc::UnboundedSender<Responder>);

        #[async_trait::async_trait]
        impl SessionHandler for Peer {
            async fn on_message(&self, _: SessionId, _: Packet, _: SessionSender) {}
            async fn on_request(&self, _: SessionId, packet: Packet, r: Responder) {
                if packet.biz_type() == MessageType::PingRequest as u8 {
                    let _ = self.0.send(r);
                } else {
                    let _ = r.respond(packet.into_payload()).await;
                }
            }
        }

        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let server = msgtrans::TransportServerBuilder::new()
            .protocol(msgtrans::TcpServerConfig::new(&addr).unwrap())
            .build(Arc::new(Peer(tx)))
            .await
            .unwrap();
        let bg = server.clone();
        let serving = tokio::spawn(async move { bg.serve().await });
        timeout(Duration::from_secs(3), async {
            while tokio::net::TcpStream::connect(&addr).await.is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let mut client = msgtrans::TransportClientBuilder::new()
            .protocol(msgtrans::TcpClientConfig::new(&addr).unwrap())
            .build()
            .await
            .unwrap();
        client.connect().await.unwrap();
        let client = Arc::new(client);
        let mut tasks = JoinSet::new();
        let pong = Bytes::from(encode_message(&PongResponse { timestamp: 1 }).unwrap());
        timeout(Duration::from_secs(12), async {
            schedule(&mut tasks, 9, Some(&client));
            let slow = rx.recv().await.unwrap();
            let foreground = timeout(
                Duration::from_secs(1),
                client.request(b"foreground".as_slice()),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(foreground.as_ref(), b"foreground");
            let confirmation = rx.recv().await.unwrap();
            let _ = slow.respond(pong.clone()).await;
            confirmation.respond(pong.clone()).await.unwrap();
            let result = tasks.join_next().await.unwrap().unwrap();
            assert!(result.alive);
            assert!(client.is_connected().await);

            schedule(&mut tasks, 9, Some(&client));
            let stale = rx.recv().await.unwrap();
            let _silent = rx.recv().await.unwrap();
            let _ = stale.respond(pong).await;
            let result = tasks.join_next().await.unwrap().unwrap();
            assert!(result.lost(9, Some(&client)));
            assert!(rx.try_recv().is_err());
        })
        .await
        .unwrap();
        drop(client);
        let report = server.shutdown_with_timeout(Duration::from_secs(3)).await;
        assert!(report.clean);
        serving.abort();
    }
}

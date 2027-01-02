//! Optional per-authentication RPC metadata. Detached tasks retain only weak leases.
use super::{Bytes, Error, MessageType, RequestOptions, Result, TransportClient};
use privchat_protocol::rpc::routing::{Offer, Session, REQUEST_IDS};
use std::sync::{Arc, Weak};

pub(super) struct Binding {
    client: Weak<TransportClient>,
    session: Session,
}

async fn generation(client: &TransportClient) -> Result<u64> {
    client
        .current_session_id()
        .await
        .map(|id| id.as_u64())
        .ok_or_else(|| Error::InvalidState("RPC routing connection expired".into()))
}

pub(super) async fn offer(client: &TransportClient) -> Result<Option<Offer>> {
    if cfg!(feature = "rpc-route-v2") {
        return Offer::selective(generation(client).await?, REQUEST_IDS)
            .map(Some)
            .map_err(|_| Error::InvalidState("invalid RPC table".into()));
    }
    if !cfg!(feature = "rpc-route-v1") {
        return Ok(None);
    }
    Offer::new(generation(client).await?, REQUEST_IDS)
        .map(Some)
        .map_err(|_| Error::InvalidState("invalid RPC table".into()))
}

pub(super) async fn confirm(
    client: &Arc<TransportClient>,
    offer: Option<Offer>,
    packet: &msgtrans::Packet,
) -> Result<Option<Arc<Binding>>> {
    let Some(offer) = offer else { return Ok(None) };
    let session = offer
        .confirm(generation(client).await?, packet.metadata())
        .map_err(|_| Error::Serialization("invalid route confirmation".into()))?;
    let Some(session) = session else {
        return Ok(None);
    };
    if packet.biz_type() != MessageType::AuthorizationResponse as u8 {
        return Err(Error::Serialization(
            "wrong route confirmation direction".into(),
        ));
    }
    Ok(Some(Arc::new(Binding {
        client: Arc::downgrade(client),
        session,
    })))
}

pub(super) async fn options(
    client: &TransportClient,
    binding: Option<Weak<Binding>>,
    path: &str,
    options: RequestOptions,
) -> Result<RequestOptions> {
    let Some(binding) = binding else {
        return Ok(options);
    };
    let generation = generation(client).await?;
    let active = binding
        .upgrade()
        .filter(|b| std::ptr::eq(b.client.as_ptr(), client))
        .ok_or_else(|| Error::InvalidState("expired RPC route binding".into()))?;
    let tag = active
        .session
        .dispatch_metadata(generation, path)
        .map_err(|_| Error::InvalidState("RPC method unavailable on this connection".into()))?;
    Ok(match tag {
        Some(tag) => options.metadata(Bytes::copy_from_slice(&tag)),
        None => options,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_message, AuthorizationResponse, RpcResponse};
    use msgtrans::{Packet, Responder, SendOptions, SessionHandler, SessionId, SessionSender};
    use std::time::Duration;

    #[tokio::test]
    async fn authorization_controls_foreground_and_detached_metadata() {
        struct Peer(
            tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
            std::sync::atomic::AtomicUsize,
        );
        #[async_trait::async_trait]
        impl SessionHandler for Peer {
            async fn on_message(&self, _: SessionId, _: Packet, _: SessionSender) {}
            async fn on_request(&self, _: SessionId, p: Packet, r: Responder) {
                self.0.send(p.metadata().to_vec()).unwrap();
                if p.biz_type() == 1 {
                    let mut ack = p.metadata().to_vec();
                    if !ack.is_empty() {
                        if ack[0] == 0x93 {
                            ack.truncate(35);
                            ack[0] = 0x94;
                            ack[1..3].copy_from_slice(&34u16.to_be_bytes());
                            ack.extend_from_slice(&88u16.to_be_bytes());
                        } else {
                            ack[0] = 0x92;
                        }
                        match self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                            0 => (),
                            1 => ack.clear(),
                            _ => {
                                ack.pop();
                            }
                        }
                    }
                    let response = AuthorizationResponse {
                        success: true,
                        ..Default::default()
                    };
                    r.respond_with_options(
                        Bytes::from(encode_message(&response).unwrap()),
                        SendOptions::new().biz_type(2).metadata(ack.into()),
                    )
                    .await
                    .unwrap();
                } else {
                    let response = RpcResponse {
                        code: 0,
                        message: String::new(),
                        data: Some(b"{}".to_vec()),
                    };
                    r.respond(encode_message(&response).unwrap()).await.unwrap();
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
            .build(Arc::new(Peer(tx, Default::default())))
            .await
            .unwrap();
        let bg = server.clone();
        let task = tokio::spawn(async move { bg.serve().await });
        tokio::time::timeout(Duration::from_secs(3), async {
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
        let (mut state, _dir) = crate::tests::new_seeded_state("rpc-route").await;
        state.transport = Some(client.clone());
        let selective = cfg!(feature = "rpc-route-v2");
        let enabled = selective || cfg!(feature = "rpc-route-v1");
        state
            .authenticate(10001, "token".into(), "device".into())
            .await
            .unwrap();
        let proposal = rx.try_recv().unwrap();
        assert_eq!(
            proposal.first().copied(),
            enabled.then_some(if selective { 0x93 } else { 0x90 })
        );
        let old = state.route_binding.as_ref().map(Arc::downgrade);
        assert_eq!(old.is_some(), enabled);
        state
            .rpc_call_json("file/get_url".into(), serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            if enabled {
                vec![0x91, 0, 2, 0, 88]
            } else {
                vec![]
            }
        );
        let _: serde_json::Value = crate::State::rpc_call_typed_detached(
            &client,
            old.clone(),
            "sync/get_difference",
            &(),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            if enabled && !selective {
                vec![0x91, 0, 2, 0, 105]
            } else {
                vec![]
            }
        );
        if enabled && !selective {
            assert!(state
                .rpc_call_json("config/get".into(), serde_json::json!({}))
                .await
                .is_err());
            assert!(rx.try_recv().is_err());
        }
        if enabled {
            state
                .authenticate(10001, "token".into(), "device".into())
                .await
                .unwrap();
            assert_eq!(rx.try_recv().unwrap(), proposal);
            assert!(state.route_binding.is_none());
            assert!(options(&client, old, "file/get_url", RequestOptions::new())
                .await
                .is_err());
            assert!(state
                .authenticate(10001, "token".into(), "device".into())
                .await
                .is_err());
            assert!(!client.is_connected().await);
        }
        let _ = client.shutdown().await;
        let _ = server.shutdown().await;
        task.abort();
    }
}

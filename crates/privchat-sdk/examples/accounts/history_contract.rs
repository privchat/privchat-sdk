//! Opt-in verification over the real SDK transport. Never print message IDs or bodies.
use crate::account_manager::{MultiAccountManager, DIRECT_SYNC_CHANNEL_TYPE};
use privchat_protocol::rpc::{
    routes::{message_history, sync},
    sync::{BatchGetChannelPtsRequest, BatchGetChannelPtsResponse, ChannelIdentifier},
    ClientSubmitResponse,
};
use serde_json::{json, Value};
use std::io::Error;

pub async fn verify(
    manager: &MultiAccountManager,
    channel: u64,
    other: u64,
    receipt: &ClientSubmitResponse,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let id = receipt
        .server_msg_id
        .filter(|n| *n > 0)
        .ok_or_else(|| Error::other("missing history id"))?;
    let pts = receipt
        .pts
        .filter(|n| *n > 0)
        .ok_or_else(|| Error::other("missing history PTS"))?;
    let batch: BatchGetChannelPtsResponse = manager
        .rpc_typed(
            "alice",
            sync::BATCH_GET_CHANNEL_PTS,
            &BatchGetChannelPtsRequest {
                channels: [channel, other, channel]
                    .into_iter()
                    .map(|channel_id| ChannelIdentifier {
                        channel_id,
                        channel_type: DIRECT_SYNC_CHANNEL_TYPE,
                    })
                    .collect(),
            },
        )
        .await?;
    if batch.channel_pts_map.len() != 2
        || batch.channel_pts_map.iter().any(|r| {
            r.channel_id != channel
                || r.channel_type != DIRECT_SYNC_CHANNEL_TYPE
                || r.current_pts < pts
        })
    {
        return Err(Error::other("batch PTS visibility or order mismatch").into());
    }
    let delta: privchat_protocol::rpc::sync::GetDifferenceResponse = manager
        .rpc_typed(
            "alice",
            sync::GET_DIFFERENCE,
            &privchat_protocol::rpc::sync::GetDifferenceRequest {
                channel_id: channel,
                channel_type: DIRECT_SYNC_CHANNEL_TYPE,
                last_pts: pts - 1,
                limit: Some(1),
            },
        )
        .await?;
    if delta.current_pts < pts
        || delta.commits.len() != 1
        || delta.commits[0].server_msg_id != id
        || delta.commits[0].pts != pts
        || delta.commits[0].channel_id != channel
        || delta.has_more != (delta.current_pts > pts)
    {
        return Err(Error::other("difference does not match committed receipt").into());
    }
    let sdk = manager.sdk("alice")?;
    verify_window(&sdk, channel, id, pts, "hello").await?;
    println!("PASS SDK authorized PTS and committed history window");
    Ok(())
}

pub async fn verify_window(
    sdk: &privchat_sdk::PrivchatSdk,
    channel: u64,
    id: u64,
    pts: u64,
    query: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let history: Value = sdk
        .rpc_call_typed(
            message_history::GET,
            &json!({"channel_id":channel,"limit":20}),
        )
        .await?;
    let row = history["messages"]
        .as_array()
        .and_then(|rows| rows.iter().find(|m| m["message_id"] == id))
        .ok_or_else(|| Error::other("committed message missing from history"))?;
    if row["message_seq"] != pts
        || row["channel_id"] != channel
        || history["snapshot_latest_message_pts"]
            .as_u64()
            .is_none_or(|n| n < pts)
        || history["snapshot_latest_message_id"]
            .as_u64()
            .is_none_or(|n| n == 0)
    {
        return Err(Error::other("history snapshot mismatch").into());
    }
    let context: Value = sdk
        .rpc_call_typed(
            message_history::AROUND,
            &json!({"channel_id":channel,"message_id":id,"before_limit":0,"after_limit":0}),
        )
        .await?;
    if &context["anchor_message"] != row
        || context["before_messages"] != json!([])
        || context["after_messages"] != json!([])
    {
        return Err(Error::other("history anchor mismatch").into());
    }
    let result: Value = sdk
        .rpc_call_typed(
            message_history::SEARCH,
            &json!({"scope":"CHANNEL","channel_id":channel,"query":query}),
        )
        .await?;
    if !result["hits"].as_array().is_some_and(|hits| {
        hits.iter().any(|hit| {
            hit["message_id"] == id
                && hit["channel_id"] == channel
                && hit.get("content").is_none()
                && hit["snippet"].as_str().is_some_and(|s| s.contains(query))
                && hit["highlight_ranges"]
                    .as_array()
                    .is_some_and(|v| !v.is_empty())
        })
    }) {
        return Err(Error::other("history snippet mismatch").into());
    }
    Ok(())
}

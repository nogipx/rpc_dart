// SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
// SPDX-License-Identifier: MIT
use super::Connection;
use crate::{Call, RpcSecurityPolicy, Status, rpc::streams::Packet, wire::Frame};
use std::sync::Arc;
use tokio::sync::mpsc;

impl Connection {
    pub async fn route(
        self: &Arc<Self>,
        frame: Frame,
        incoming: &mpsc::Sender<Call>,
    ) -> Result<(), Status> {
        let id = frame.id;
        let mut metadata = match frame.metadata(&self.policy, self.role.owns(id)) {
            Ok(m) => m,
            Err(error) => {
                let close = {
                    let mut state = self.state.lock().unwrap();
                    state.violations += 1;
                    self.policy.close_on_protocol_error
                        || state.violations >= RpcSecurityPolicy::MAX_POLICY_VIOLATIONS
                };
                if close {
                    return Err(error);
                }
                self.reject(id, error).await?;
                return Ok(());
            }
        };
        let end = frame.end();
        if let Some(meta) = &metadata {
            if self.handle_grant(id, meta) {
                return Ok(());
            }
            if meta.path.is_some() {
                if !self
                    .policy
                    .is_acceptable_content_type(meta.get("content-type"))
                {
                    self.reject(id, Status::new(3, "Invalid request content-type"))
                        .await?;
                    return Ok(());
                }
                let call = match self.insert(Some(id), meta.clone()) {
                    Ok(call) => call,
                    Err(error) => {
                        self.reject(id, error).await?;
                        return Ok(());
                    }
                };
                if let Some(timeout) = meta
                    .get("grpc-timeout")
                    .and_then(crate::rpc::streams::parse_timeout)
                {
                    self.deadline(id, call.receiver.closed.clone(), timeout);
                }
                if !end && let Some(frame) = self.advertise(id) {
                    self.emit(frame).await?;
                }
                if incoming.try_send(call).is_err() {
                    return Ok(());
                }
                if !end {
                    return Ok(());
                }
                metadata = None;
            } else if meta.get("x-rpc-client-cancelled") == Some("true") && !self.role.owns(id) {
                self.end(
                    id,
                    Status::new(
                        1,
                        crate::core::status::decode_message(
                            meta.get("x-rpc-cancellation-reason").unwrap_or(""),
                        ),
                    ),
                    None,
                );
                return Ok(());
            }
        }
        let destination = {
            let mut s = self.state.lock().unwrap();
            s.slots
                .get_mut(&id)
                .filter(|slot| !slot.inbound_done)
                .map(|slot| {
                    if let Some(status) =
                        metadata.as_ref().and_then(crate::rpc::streams::read_status)
                    {
                        slot.status = Some(status);
                    }
                    slot.inbound_done = end;
                    if frame.flags & 2 == 0 || end {
                        slot.first_request = true;
                    }
                    (
                        slot.events.clone(),
                        slot.status.clone(),
                        slot.budget.clone(),
                        slot.event_budget.clone(),
                    )
                })
        };
        let is_data = frame.flags & 2 == 0;
        let wire_bytes = if is_data { frame.payload.len() } else { 0 };
        let Some((sink, terminal, stream_budget, events)) = destination else {
            if wire_bytes > 0 && self.policy.flow_control_connection_window_bytes.is_some() {
                self.emit(Self::grant(0, wire_bytes as i64, 0)).await?;
            }
            return Ok(());
        };
        let cost = metadata.as_ref().map_or(frame.payload.len(), |meta| {
            meta.headers
                .iter()
                .map(|(k, v)| 64 + k.encode_utf16().count() + v.encode_utf16().count())
                .sum::<usize>()
                .max(frame.payload.len())
        });
        let payload = if is_data {
            frame.payload
        } else {
            bytes::Bytes::new()
        };
        let permits = (
            self.budget
                .clone()
                .try_acquire_many_owned(u32::try_from(cost).unwrap_or(u32::MAX)),
            stream_budget.try_acquire_many_owned(u32::try_from(cost).unwrap_or(u32::MAX)),
            events.try_acquire_many_owned(u32::from(wire_bytes > 0)),
        );
        let (Ok(budget), Ok(stream_permit), Ok(event_permit)) = permits else {
            self.reject(id, Status::limit("RPC receive buffer full"))
                .await?;
            if wire_bytes > 0 && self.policy.flow_control_connection_window_bytes.is_some() {
                self.emit(Self::grant(0, wire_bytes as i64, 0)).await?;
            }
            return Ok(());
        };
        let packet = Packet::new(
            self,
            id,
            payload,
            metadata,
            end,
            (budget, stream_permit),
            event_permit,
        );
        if sink.try_send(packet).is_err() {
            self.reject(id, Status::limit("Call buffer full")).await?;
        } else if self.role.owns(id) && end {
            self.end(
                id,
                terminal.unwrap_or_else(|| Status::invalid("Response ended without grpc-status")),
                None,
            );
        }
        Ok(())
    }
    pub(crate) async fn reject(&self, id: u32, status: Status) -> Result<(), Status> {
        self.end(id, status.clone(), None);
        if id != 0 {
            self.emit(self.terminal(id, &status)?).await?;
        }
        Ok(())
    }
}

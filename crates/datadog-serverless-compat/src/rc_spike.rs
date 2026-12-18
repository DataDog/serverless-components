// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::env;

use futures::{
    SinkExt, StreamExt,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use rc_x509_client::{
    AppInfo, EndpointHostname, Payload, ShutdownSignal,
    codec::{ClientToServer, DecodingError, ServerToClient},
    connection::{ConnectionEvent, ConnectionUpdate},
    dispatch::{DispatchError, DispatchResult, new_dispatcher_interconnect},
    entrypoint::{LibraryEntrypoint, Main},
    host_runtime::{Connection, ConnectionErr},
};
use rc_x509_proto::{
    decode, encode,
    magic_tunnel::{
        remote_config::v1::{PingRequest, PingResponse},
        v1::{MagicTunnelResponse, magic_tunnel_response},
    },
    protocol::v1::{
        DispatchRequestPayload, DispatchResponsePayload, dispatch_request_payload,
        dispatch_response_payload,
    },
};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, http::HeaderValue};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

const PING_URI: &str = "rc.x509.magic_tunnel.remote_config.v1.DebugService/Ping";

#[derive(Debug)]
struct WsConn {
    tx: UnboundedSender<Message>,
    rx: Option<UnboundedReceiver<Result<ServerToClient, DecodingError>>>,
}

impl Connection for WsConn {
    type Incoming = UnboundedReceiver<Result<ServerToClient, DecodingError>>;

    async fn send(&mut self, payload: ClientToServer) -> Result<(), ConnectionErr> {
        self.tx
            .unbounded_send(Message::Binary(payload.into()))
            .map_err(|_| ConnectionErr::Closed)
    }

    fn take_recv_stream(&mut self) -> Option<Self::Incoming> {
        self.rx.take()
    }
}

fn handle(payload: Payload) -> Result<DispatchResponsePayload, DispatchError> {
    let Ok(req) = decode::<DispatchRequestPayload>(payload.into_bytes()) else {
        return Err(DispatchError::NoDispatchHandler);
    };
    let Some(dispatch_request_payload::Payload::MagicTunnel(mt)) = req.payload else {
        return Err(DispatchError::NoDispatchHandler);
    };
    if mt.uri != PING_URI {
        return Err(DispatchError::NoDispatchHandler);
    }

    let result = match decode::<PingRequest>(mt.request) {
        Ok(ping) => {
            info!(
                connection_id = %ping.connection_id,
                reason = %ping.reason,
                bytes = ping.payload.len(),
                "RC v2 spike: received PING"
            );
            magic_tunnel_response::Result::Response(encode(&PingResponse::default()))
        }
        Err(e) => magic_tunnel_response::Result::HandlerError(e.to_string()),
    };

    Ok(DispatchResponsePayload {
        payload: Some(dispatch_response_payload::Payload::MagicTunnel(
            MagicTunnelResponse {
                result: Some(result),
            },
        )),
    })
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let filter = env::var("DD_LOG_LEVEL")
        .unwrap_or_else(|_| "info,rc_x509_client=debug,datadog_serverless_compat=debug".into());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(filter))
        .try_init();

    #[cfg(feature = "fips")]
    let _ = rustls::crypto::default_fips_provider().install_default();
    #[cfg(not(feature = "fips"))]
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let site = env::var("DD_SITE").unwrap_or_else(|_| "datadoghq.com".into());
    let host = format!("config.{site}");
    let api_key = env::var("DD_API_KEY")?;

    let mut req = format!("wss://{host}/api/v2/ws").into_client_request()?;
    req.headers_mut()
        .insert("DD-API-KEY", HeaderValue::from_str(&api_key)?);

    let (ws, _) = tokio_tungstenite::connect_async(req).await?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    let (out_tx, mut out_rx) = unbounded::<Message>();
    let (in_tx, in_rx) = unbounded::<Result<ServerToClient, DecodingError>>();

    tokio::spawn(async move {
        while let Some(msg) = out_rx.next().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                Message::Binary(b) => {
                    if in_tx
                        .unbounded_send(ServerToClient::try_from(b.as_ref()))
                        .is_err()
                    {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        warn!("RC v2 spike: websocket closed");
    });

    let (publisher, mut dispatch_stream, responder) = new_dispatcher_interconnect();
    tokio::spawn(async move {
        while let Some(d) = dispatch_stream.next().await {
            let _ = responder
                .send_response(DispatchResult {
                    correlation_id: d.correlation_id,
                    result: handle(d.payload),
                })
                .await;
        }
    });

    let (shutdown, _ctl) = ShutdownSignal::new();
    let endpoint = EndpointHostname::try_from(host).map_err(|e| format!("{e:?}"))?;
    let conn = WsConn {
        tx: out_tx,
        rx: Some(in_rx),
    };
    let events = futures::stream::iter([
        ConnectionUpdate::new(ConnectionEvent::Init),
        ConnectionUpdate::new(ConnectionEvent::Connected(conn, publisher, endpoint)),
    ])
    .chain(futures::stream::pending());

    Main::new(AppInfo::new(
        "datadog-serverless-compat",
        env!("CARGO_PKG_VERSION"),
    ))
    .entrypoint(shutdown, events)
    .await;

    Ok(())
}

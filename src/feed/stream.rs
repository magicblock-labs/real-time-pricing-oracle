use std::{
    mem,
    time::{Duration, Instant},
};

use bytes::BytesMut;
use ratchet_rs::{
    deflate::DeflateExtProvider, HeaderValue, Message, PayloadType, TryIntoRequest, UpgradedClient,
    WebSocketClientBuilder, WebSocketStream,
};
use rustls::pki_types::ServerName;
use tokio::{net::TcpStream, time};
use tokio_rustls::TlsConnector;
use tracing::{info, warn};
use url::Url;

use super::{FrameError, Observations, Subscription};
use crate::{publisher::Latest, Result};

impl Subscription {
    pub async fn read(self, latest: &Latest, tls: TlsConnector) {
        loop {
            for url in &self.upstream.urls {
                if let Err(error) = self.run_websocket(latest, &tls, url).await {
                    warn!(
                        host = Url::parse(url).ok().as_ref().and_then(Url::host_str),
                        period_ms = self.period.as_millis(),
                        feeds = self.source.len(),
                        %error,
                        "Oracle feed connection failed; retrying"
                    );
                }
            }
            time::sleep(Duration::from_secs(3)).await;
        }
    }

    async fn run_websocket(
        &self,
        latest: &Latest,
        tls: &TlsConnector,
        endpoint: &str,
    ) -> Result<()> {
        let url = Url::parse(endpoint)?;
        let host = url
            .host_str()
            .ok_or("missing WebSocket host")?
            .trim_matches(['[', ']']);
        let port = url
            .port_or_known_default()
            .ok_or("missing WebSocket port")?;
        let mut request = (&url).try_into_request()?;
        request
            .headers_mut()
            .insert("AUTHORIZATION", HeaderValue::from_str(&self.upstream.auth)?);
        let UpgradedClient { mut websocket, .. } = time::timeout(Duration::from_secs(10), async {
            let socket = TcpStream::connect((host, port)).await?;
            let stream: Box<dyn WebSocketStream> = if url.scheme() == "wss" {
                let server_name = ServerName::try_from(host.to_owned())?;
                Box::new(tls.connect(server_name, socket).await?)
            } else {
                Box::new(socket)
            };
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                WebSocketClientBuilder::default()
                    .extension(DeflateExtProvider::default())
                    .subscribe(stream, request)
                    .await?,
            )
        })
        .await??;
        for req in &self.requests {
            websocket.write(req.as_bytes(), PayloadType::Text).await?;
        }
        info!(
            host,
            feeds = self.source.len(),
            subscriptions = self.requests.len(),
            "Requested oracle feed subscription"
        );

        let mut bytes = BytesMut::new();
        let mut observations = Observations {
            items: Vec::with_capacity(self.source.len()),
            invalid: 0,
        };
        let mut report = Instant::now();
        loop {
            if observations.invalid > 0 && report.elapsed() >= Duration::from_secs(10) {
                let invalid = mem::take(&mut observations.invalid);
                warn!(
                    host,
                    invalid, "Ignored invalid oracle observations or frames"
                );
                report = Instant::now();
            }

            let message = time::timeout(Duration::from_secs(60), websocket.read(&mut bytes))
                .await
                .map_err(|_| "WebSocket read timed out")??;
            match message {
                Message::Text => {
                    match self.source.decode(&bytes, &mut observations) {
                        Ok(()) => latest.record(observations.items.drain(..)),
                        Err(FrameError::Invalid) => observations.invalid += 1,
                        Err(FrameError::Rejected) => {
                            return Err("feed subscription rejected".into())
                        }
                    }
                    bytes.clear();
                }
                Message::Binary => bytes.clear(),
                Message::Close(_) => return Err("WebSocket closed".into()),
                _ => {}
            }
        }
    }
}

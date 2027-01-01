//! SSH carries unmodified stdio JSON-RPC. The remote command is constant.
//! Pin the host key before sending any credentials. Never serialize a password.
use russh::{
    client,
    keys::{HashAlg, PrivateKeyWithHashAlg},
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Host {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub fingerprint: String,
    pub identity: String,
}

pub(super) struct Client(String);
impl client::Handler for Client {
    type Error = russh::Error;
    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let actual = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        if self.0.is_empty() {
            return Ok(false);
        }
        Ok(self.0 == actual)
    }
}
impl Host {
    pub async fn connect(
        &self,
        password: &str,
        pem: &str,
    ) -> Result<
        (client::Handle<Client>, russh::Channel<client::Msg>),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        if self.fingerprint.is_empty() {
            return Err("请先核实主机指纹".into());
        }
        let mut config = client::Config::default();
        config.keepalive_interval = Some(Duration::from_secs(20));
        let mut session = client::connect(
            Arc::new(config),
            (self.host.as_str(), self.port),
            Client(self.fingerprint.clone()),
        )
        .await?;
        let auth = if self.identity.is_empty() && pem.is_empty() {
            session.authenticate_password(&self.user, password).await?
        } else {
            let pass = (!password.is_empty()).then_some(password);
            let key = if !pem.is_empty() {
                russh::keys::decode_secret_key(pem, pass)?
            } else {
                russh::keys::load_secret_key(pie_core::storage::expand_tilde(&self.identity), pass)?
            };
            let hash = session.best_supported_rsa_hash().await?.flatten();
            session
                .authenticate_publickey(&self.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await?
        };
        if !auth.success() {
            return Err("SSH 认证失败".into());
        }
        let mut channel = session.channel_open_session().await?;
        channel.exec(true, "pie server --attach").await?;
        if !matches!(channel.wait().await, Some(russh::ChannelMsg::Success)) {
            return Err("远端无法启动 pie server".into());
        }
        Ok((session, channel))
    }
}

pub(super) async fn fingerprint(host: &str, port: u16) -> Result<String, russh::Error> {
    struct Probe(tokio::sync::oneshot::Sender<String>);
    impl client::Handler for Probe {
        type Error = russh::Error;
        async fn check_server_key(
            &mut self,
            key: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            let (dummy, _) = tokio::sync::oneshot::channel();
            let _ = std::mem::replace(&mut self.0, dummy)
                .send(key.public_key().fingerprint(HashAlg::Sha256).to_string());
            Ok(false)
        }
    }
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let result =
        client::connect(Arc::new(client::Config::default()), (host, port), Probe(tx)).await;
    rx.try_recv()
        .map_err(|_| result.err().unwrap_or(russh::Error::Disconnect))
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::{
        Channel, ChannelId,
        server::{self, Msg, Session},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Mock;
    impl server::Handler for Mock {
        type Error = russh::Error;
        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> Result<server::Auth, Self::Error> {
            assert_eq!((user, password), ("test", "temporary"));
            Ok(server::Auth::Accept)
        }
        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
        async fn exec_request(
            &mut self,
            channel: ChannelId,
            command: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            assert_eq!(command, b"pie server --attach");
            session.channel_success(channel)
        }
        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.data(channel, data.to_vec())
        }
    }
    #[tokio::test]
    async fn pin_before_auth_and_use_stdio() {
        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let expected = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        let mut config = server::Config::default();
        config.keys.push(key);
        config.auth_rejection_time = Duration::ZERO;
        let config = Arc::new(config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                if let Ok(session) = server::run_stream(config.clone(), stream, Mock).await {
                    let _ = session.await;
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(8), async {
            let fp = fingerprint("127.0.0.1", port).await.unwrap();
            assert_eq!(fp, expected);
            let mut host = Host {
                host: "127.0.0.1".into(),
                port,
                user: "test".into(),
                fingerprint: "changed".into(),
                identity: String::new(),
            };
            assert!(host.connect("must not arrive", "").await.is_err());
            host.fingerprint = fp;
            let (_session, c) = host.connect("temporary", "").await.unwrap();
            let mut stream = c.into_stream();
            stream.write_all(b"abc\n").await.unwrap();
            let mut reply = [0; 4];
            stream.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"abc\n");
        })
        .await
        .unwrap();
        server.abort();
    }
}

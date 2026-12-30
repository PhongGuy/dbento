//! An in-process SSH server for texts no real one would send: it takes any user, asks one planted
//! question whose every answer is wrong, and may accept one password and then forward.

use std::borrow::Cow;
use std::sync::Arc;

use russh::Channel;
use russh::keys::ssh_key::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Response, Session};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// A running server; dropping it stops taking connections.
pub struct PlantedSsh {
    port: u16,
    host_key: String,
    task: JoinHandle<()>,
}

impl PlantedSsh {
    /// Serves on a free loopback port. Keyboard-interactive asks `question`, echoed, and refuses
    /// whatever is answered; the password method takes `password` alone.
    pub async fn start(question: &'static str, password: &'static str) -> PlantedSsh {
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]));
        let host_key = key
            .public_key()
            .to_openssh()
            .expect("encoding the planted host key");
        let config = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: std::time::Duration::ZERO,
            ..server::Config::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binding the planted SSH server");
        let port = listener
            .local_addr()
            .expect("the planted server's port")
            .port();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    let asker = Asker { question, password };
                    if let Ok(session) = server::run_stream(config, stream, asker).await {
                        let _ = session.await;
                    }
                });
            }
        });
        PlantedSsh {
            port,
            host_key,
            task,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The line that makes a known_hosts file trust this server under `host`.
    pub fn known_hosts_line(&self, host: &str) -> String {
        format!("[{host}]:{} {}\n", self.port, self.host_key)
    }
}

impl Drop for PlantedSsh {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Asker {
    question: &'static str,
    password: &'static str,
}

impl server::Handler for Asker {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, russh::Error> {
        Ok(if password == self.password {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _: &str,
        _: &str,
        response: Option<Response<'a>>,
    ) -> Result<Auth, russh::Error> {
        Ok(match response {
            Some(_) => Auth::reject(),
            None => Auth::Partial {
                name: Cow::Borrowed(""),
                instructions: Cow::Borrowed(""),
                prompts: Cow::Owned(vec![(Cow::Borrowed(self.question), true)]),
            },
        })
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), russh::Error> {
        // Dropping `reply` refuses the channel, which is what a target nobody listens on gets.
        let Ok(port) = u16::try_from(port) else {
            return Ok(());
        };
        if let Ok(mut target) = TcpStream::connect((host, port)).await {
            reply.accept().await;
            tokio::spawn(async move {
                let _ =
                    tokio::io::copy_bidirectional(&mut channel.into_stream(), &mut target).await;
            });
        }
        Ok(())
    }
}

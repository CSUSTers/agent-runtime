//! The fetch proxy of one command. The test plays the broker and the fetch command.

// Not every test program needs all of it.
#![allow(dead_code)]

use agent_runtime::{
    config::FetchClaimLimits,
    fetch_protocol::{
        BrokerFrame, BrokerHello, ClientFrame, FETCH_PROTOCOL_VERSION, FetchCredentials,
        FetchRequestHead, FetchResponseEnd, FetchResponseHead, read_client_frame,
        write_broker_frame,
    },
    runtime_fetch_proxy::{CommandControlPacket, CommandLaunch, RuntimeFetchProxy},
    runtime_security::RuntimeFetchSecurity,
    workspace_budget::WorkspaceBudget,
};
use bytes::Bytes;
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use sha2::{Digest as _, Sha256};
use std::{
    io::{self, IoSlice},
    mem::MaybeUninit,
    os::fd::{AsFd as _, AsRawFd as _, BorrowedFd},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::net::{UnixListener, UnixStream};

/// The same as in support/broker.rs, so that a test can connect the two.
const KEY: &[u8] = b"a sufficiently long broker test signing key";

pub struct Command {
    pub launch: CommandLaunch,
    pub broker: UnixListener,
    pub proxy: RuntimeFetchProxy,
    directory: tempfile::TempDir,
}

impl Command {
    pub fn new(max_concurrency: u16, max_requests: u16) -> Self {
        Self::with_request_bytes(max_concurrency, max_requests, 8 * 1024 * 1024)
    }

    pub fn with_policy(policy: &str) -> Self {
        Self::create(2, 20, 8 * 1024 * 1024, |proxy| proxy.with_policy(policy))
    }

    pub fn with_credentials(policy: &str, credentials: FetchCredentials) -> Self {
        Self::create(2, 20, 8 * 1024 * 1024, |proxy| {
            proxy.with_policy(policy).with_credentials(credentials)
        })
    }

    /// Like a command in the namespace sandbox.
    pub fn with_tunnels(policy: &str) -> Self {
        Self::create(2, 20, 8 * 1024 * 1024, |proxy| {
            proxy.with_policy(policy).with_tunnels()
        })
    }

    pub fn with_request_bytes(
        max_concurrency: u16,
        max_requests: u16,
        max_request_bytes: u64,
    ) -> Self {
        Self::create(max_concurrency, max_requests, max_request_bytes, |proxy| {
            proxy
        })
    }

    fn create(
        max_concurrency: u16,
        max_requests: u16,
        max_request_bytes: u64,
        configure: impl FnOnce(RuntimeFetchProxy) -> RuntimeFetchProxy,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("broker.sock");
        let broker = UnixListener::bind(&socket).unwrap();
        let limits = FetchClaimLimits {
            protocol_version: FETCH_PROTOCOL_VERSION,
            policy_version: "policy-v1".to_string(),
            max_concurrency,
            max_requests,
            max_request_bytes,
            max_response_bytes: 32 * 1024 * 1024,
        };
        let workspace = directory.path().join("workspaces");
        std::fs::create_dir(&workspace).unwrap();
        let proxy = RuntimeFetchProxy::enabled(
            RuntimeFetchSecurity::new(&socket, KEY, limits).unwrap(),
            WorkspaceBudget::new(&workspace, 1024 * 1024).unwrap(),
        );
        let proxy = configure(proxy);
        let launch = launch(&proxy);
        Self {
            launch,
            broker,
            proxy,
            directory,
        }
    }

    /// A second command of the same runtime.
    pub fn another_launch(&self) -> CommandLaunch {
        launch(&self.proxy)
    }

    /// The directory that the command sees as `/workspace`.
    pub fn workspace(&self) -> PathBuf {
        let name = data_encoding::HEXLOWER.encode(&Sha256::digest("namespace"));
        self.directory.path().join("workspaces").join(name)
    }

    /// Starts a request like the fetch command does and returns its end of the session.
    pub fn request(&self, timeout_ms: u64) -> io::Result<UnixStream> {
        self.request_from(&self.launch, timeout_ms)
    }

    pub fn request_from(&self, launch: &CommandLaunch, timeout_ms: u64) -> io::Result<UnixStream> {
        let (local, transferred) = UnixStream::pair()?;
        send_packet(launch, &packet(timeout_ms), &[transferred.as_fd()])?;
        Ok(local)
    }

    pub fn send_packet(&self, payload: &[u8], descriptors: &[BorrowedFd<'_>]) -> io::Result<()> {
        send_packet(&self.launch, payload, descriptors)
    }

    /// The real fetch command, connected to this proxy like in the sandbox.
    pub fn fetch(&self, args: &[&str]) -> tokio::process::Command {
        let control = self.launch.control_source.try_clone().unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_fetch"));
        command
            .args(args)
            .env_clear()
            .envs(self.launch.environment.iter().cloned())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(control.as_raw_fd(), 4) == -1
                    || libc::fcntl(4, libc::F_SETFD, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
    }

    /// Accepts the next session as the broker, up to its request head.
    pub async fn accept(&self) -> UnixStream {
        self.accept_request().await.0
    }

    pub async fn accept_request(&self) -> (UnixStream, FetchRequestHead) {
        let (mut stream, _) = self.broker.accept().await.unwrap();
        assert!(matches!(
            read_client_frame(&mut stream).await.unwrap(),
            ClientFrame::Hello(_)
        ));
        let hello = BrokerFrame::Hello(BrokerHello {
            protocol_version: FETCH_PROTOCOL_VERSION,
        });
        write_broker_frame(&mut stream, &hello).await.unwrap();
        assert!(matches!(
            read_client_frame(&mut stream).await.unwrap(),
            ClientFrame::Auth(_)
        ));
        write_broker_frame(&mut stream, &BrokerFrame::Authenticated)
            .await
            .unwrap();
        let ClientFrame::Request(request) = read_client_frame(&mut stream).await.unwrap() else {
            panic!("the request head is missing");
        };
        (stream, request)
    }
}

/// What the fetch command sends together with its end of the session.
pub fn packet(timeout_ms: u64) -> Vec<u8> {
    let packet = CommandControlPacket {
        protocol_version: FETCH_PROTOCOL_VERSION,
        request: FetchRequestHead {
            protocol_version: FETCH_PROTOCOL_VERSION,
            method: "GET".to_string(),
            url: "https://public.example/".to_string(),
            headers: Vec::new(),
            follow: false,
            check_status: false,
            timeout_ms: Some(timeout_ms),
            declared_body_bytes: Some(0),
        },
        output_path: None,
    };
    serde_json::to_vec(&packet).unwrap()
}

fn launch(proxy: &RuntimeFetchProxy) -> CommandLaunch {
    proxy
        .bind_command(
            "namespace",
            "run",
            "command".to_string(),
            Duration::from_secs(60),
        )
        .unwrap()
}

fn send_packet(
    launch: &CommandLaunch,
    payload: &[u8],
    descriptors: &[BorrowedFd<'_>],
) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(64))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    if !descriptors.is_empty() {
        assert!(ancillary.push(SendAncillaryMessage::ScmRights(descriptors)));
    }
    let payload = [IoSlice::new(payload)];
    sendmsg(
        &launch.control_source,
        &payload,
        &mut ancillary,
        SendFlags::NOSIGNAL,
    )?;
    Ok(())
}

/// Finishes an accepted request as the broker and returns the request body.
pub async fn answer(
    stream: &mut UnixStream,
    headers: &[(&str, &str)],
    body: &'static [u8],
) -> Vec<u8> {
    write_broker_frame(stream, &BrokerFrame::Continue)
        .await
        .unwrap();
    let mut received = Vec::new();
    loop {
        match read_client_frame(stream).await.unwrap() {
            ClientFrame::BodyChunk(chunk) => received.extend_from_slice(&chunk),
            ClientFrame::BodyEnd => break,
            frame => panic!("unexpected frame: {frame:?}"),
        }
    }
    let head = BrokerFrame::ResponseHead(FetchResponseHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        status: 200,
        reason: "OK".to_string(),
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
    });
    write_broker_frame(stream, &head).await.unwrap();
    if !body.is_empty() {
        write_broker_frame(
            stream,
            &BrokerFrame::ResponseChunk(Bytes::from_static(body)),
        )
        .await
        .unwrap();
    }
    let end = BrokerFrame::ResponseEnd(FetchResponseEnd {
        protocol_version: FETCH_PROTOCOL_VERSION,
        body_bytes: body.len() as u64,
    });
    write_broker_frame(stream, &end).await.unwrap();
    received
}

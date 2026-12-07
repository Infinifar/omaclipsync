//! Serialized direction control. A failed WS operation is retried unchanged over HTTP.
use crate::{
    client::{valid_uuid, Client},
    direction::*,
    state::{self, Persisted},
    Error,
};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    sync::Arc,
    time::{Duration, Instant},
};
use tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Message, WebSocket};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const WS_RETRY: Duration = Duration::from_secs(30);
const REFRESH: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    pub direction: SyncDirection,
    pub paused: bool,
}
struct Active {
    report: SyncDirectionUpdate,
    reported: Option<Instant>,
}

pub(crate) struct Authority {
    pub session_id: String,
    generation: u64,
}
#[derive(Clone, PartialEq, Eq)]
enum Mutation {
    Update(SyncDirectionUpdate),
    Revoke(SyncDirectionRevoke),
}
impl Mutation {
    fn id(&self) -> &str {
        match self {
            Self::Update(v) => &v.session_id,
            Self::Revoke(v) => &v.session_id,
        }
    }
    fn version(&self) -> u64 {
        match self {
            Self::Update(v) => v.version,
            Self::Revoke(v) => v.version,
        }
    }
    fn frame(&self) -> DirectionFrame {
        match self {
            Self::Update(v) => DirectionFrame::SyncDirectionUpdate(v.clone()),
            Self::Revoke(v) => DirectionFrame::SyncDirectionRevoke(v.clone()),
        }
    }
    fn reports(&self, policy: Option<Policy>) -> bool {
        match self {
            Self::Update(v) => policy == Some(policy_of(v)),
            Self::Revoke(_) => policy.is_none(),
        }
    }
    fn confirmed_by(&self, status: &SyncDirectionStatus) -> bool {
        if status.version != self.version() || status.session_id.as_deref() != Some(self.id()) {
            return false;
        }
        match self {
            Self::Update(v) => status_reports(status, v),
            Self::Revoke(_) => status.revoked && status.expires_at.is_none(),
        }
    }
}

fn policy_of(v: &SyncDirectionUpdate) -> Policy {
    Policy {
        direction: v.direction,
        paused: v.paused,
    }
}

fn status_reports(status: &SyncDirectionStatus, v: &SyncDirectionUpdate) -> bool {
    !status.revoked && status.direction == Some(v.direction) && status.paused == v.paused
}

enum Rejection {
    Http(u16),
    Protocol(SyncDirectionError),
}

impl Rejection {
    fn error(&self) -> Error {
        match self {
            Self::Http(code) => Error::Status(*code),
            Self::Protocol(error) => Error::Protocol(error.clone()),
        }
    }
}

#[derive(Default)]
pub(crate) struct Control {
    desired: Option<Policy>,
    active: Option<Active>,
    // All attempts are for one CAS version. A delayed request can still win
    // after a status read; retain earlier payloads until that version is settled.
    pending: Vec<Mutation>,
    socket: Option<Socket>,
    retry_ws: Option<Instant>,
    blocked: Option<Rejection>,
    generation: u64,
}
impl Control {
    pub fn configure(
        &mut self,
        client: &Client,
        s: &Persisted,
        direction: SyncDirection,
        paused: bool,
    ) -> Result<(), Error> {
        if self.blocked.take().is_some() {
            self.active = None;
        }
        self.select(Some(Policy { direction, paused }));
        if s.paired {
            self.ensure(client, s, true).map(|_| ())
        } else {
            Ok(())
        }
    }
    pub fn ensure(&mut self, client: &Client, s: &Persisted, force: bool) -> Result<String, Error> {
        let policy = self.desired.ok_or(Error::DirectionRequired)?;
        if let Some(rejection) = &self.blocked {
            return Err(rejection.error());
        }
        if let Some(active) = self.active.as_ref().filter(|v| {
            !force
                && self.pending.is_empty()
                && policy_of(&v.report) == policy
                && v.reported.is_some_and(|t| t.elapsed() < REFRESH)
        }) {
            return Ok(active.report.session_id.clone());
        }
        self.converge(client, s)?.ok_or(Error::DirectionRequired)
    }

    pub fn authorize(
        &mut self,
        client: &Client,
        s: &Persisted,
        refresh: bool,
    ) -> Result<Authority, Error> {
        let session_id = self.ensure(client, s, refresh)?;
        Ok(Authority {
            session_id,
            generation: self.generation,
        })
    }

    fn select(&mut self, desired: Option<Policy>) {
        if self.desired != desired {
            self.generation = self.generation.wrapping_add(1);
            self.desired = desired;
        }
    }

    pub fn revoke(&mut self, client: &Client, s: &Persisted) -> Result<(), Error> {
        // Change the local policy before network work; failures never re-enable data.
        self.select(None);
        if !s.paired {
            self.pending.clear();
            self.active = None;
            self.socket = None;
            return Ok(());
        }
        self.converge(client, s).map(|_| ())
    }

    fn converge(&mut self, client: &Client, s: &Persisted) -> Result<Option<String>, Error> {
        // An earlier write may win one version. Logout can additionally need a
        // paused claim to fence a delayed first activation before revoking it.
        for _ in 0..3 {
            let Some(operation) = self.plan(client, s)? else {
                return Ok(None);
            };
            self.pending.retain(|v| v != &operation);
            self.pending.push(operation.clone());
            match self.transmit(client, s, &operation) {
                Ok(ack) => {
                    let complete = operation.reports(self.desired);
                    self.confirm(operation, Some(Instant::now()));
                    if complete {
                        return Ok(self.active.as_ref().map(|_| ack.session_id));
                    }
                }
                Err(Error::Protocol(e))
                    if matches!(
                        e.code,
                        DirectionErrorCode::VersionStale | DirectionErrorCode::SessionRevoked
                    ) =>
                {
                    let status = self.read_status(client, s)?;
                    if self.accept_witness(&status) {
                        continue;
                    }
                    if self.desired.is_none()
                        && status.revoked
                        && status.session_id.as_deref() == Some(operation.id())
                    {
                        self.pending.clear();
                        self.active = None;
                        self.socket = None;
                        self.blocked = None;
                        return Ok(None);
                    }
                    let error = Error::Protocol(e);
                    self.fence_if_terminal(&error);
                    return Err(error);
                }
                Err(e) => {
                    self.fence_if_terminal(&e);
                    return Err(e);
                }
            }
        }
        Err(Error::SessionSuperseded)
    }

    fn plan(&mut self, client: &Client, s: &Persisted) -> Result<Option<Mutation>, Error> {
        if let Some(last) = self.pending.last().filter(|v| v.reports(self.desired)) {
            return Ok(Some(last.clone()));
        }
        let status = if self.active.is_none() || !self.pending.is_empty() {
            let status = self.read_status(client, s)?;
            if !self.pending.is_empty() && !self.accept_witness(&status) {
                let previous_version = self.pending[0].version() - 1;
                let unchanged = status.version == previous_version
                    && self.active.as_ref().is_none_or(|v| {
                        status.session_id.as_deref() == Some(&v.report.session_id)
                            && status_reports(&status, &v.report)
                    });
                if !unchanged {
                    let error = if status.revoked {
                        revoked()
                    } else {
                        stale(status.version)
                    };
                    self.fence_if_terminal(&error);
                    return Err(error);
                }
            }
            Some(status)
        } else {
            None
        };
        let (id, version, connect) = if let Some(active) = &self.active {
            (
                Some(active.report.session_id.clone()),
                next_version(active.report.version)?,
                false,
            )
        } else {
            let status = status.as_ref().ok_or(Error::InvalidProfile)?;
            let live = status.session_id.clone().filter(|_| !status.revoked);
            (live, next_version(status.version)?, true)
        };
        match self.desired {
            Some(policy) => {
                // WSS requires a new session to bind a socket. The retry timer
                // can only choose transport for a claim, never replace a live SID.
                let session_id = if connect {
                    self.claim_id()?
                } else {
                    id.ok_or(Error::InvalidProfile)?
                };
                Ok(Some(Mutation::Update(SyncDirectionUpdate {
                    session_id,
                    version,
                    direction: policy.direction,
                    paused: policy.paused,
                    connect,
                })))
            }
            None => match id {
                Some(session_id) => Ok(Some(Mutation::Revoke(SyncDirectionRevoke {
                    session_id,
                    version,
                }))),
                None if self.pending.is_empty() => Ok(None),
                None => Ok(Some(Mutation::Update(SyncDirectionUpdate {
                    session_id: self.claim_id()?,
                    version,
                    direction: SyncDirection::ReceiveOnly,
                    paused: true,
                    connect: true,
                }))),
            },
        }
    }

    fn claim_id(&self) -> Result<String, Error> {
        match self
            .pending
            .iter()
            .find(|v| matches!(v, Mutation::Update(report) if report.connect))
        {
            Some(v) => Ok(v.id().to_owned()),
            None => Ok(state::random_uuid()?),
        }
    }

    fn read_status(
        &mut self,
        client: &Client,
        s: &Persisted,
    ) -> Result<SyncDirectionStatus, Error> {
        client
            .direction_status(s)
            .inspect_err(|e| self.fence_if_terminal(e))
    }

    fn accept_witness(&mut self, status: &SyncDirectionStatus) -> bool {
        let Some(confirmed) = self
            .pending
            .iter()
            .find(|v| v.confirmed_by(status))
            .cloned()
        else {
            return false;
        };
        self.confirm(confirmed, None);
        true
    }

    fn confirm(&mut self, operation: Mutation, reported: Option<Instant>) {
        self.pending.clear();
        self.active = match operation {
            Mutation::Update(report) => Some(Active { report, reported }),
            Mutation::Revoke(_) => {
                self.socket = None;
                self.blocked = None;
                None
            }
        };
    }
    fn transmit(
        &mut self,
        client: &Client,
        s: &Persisted,
        op: &Mutation,
    ) -> Result<SyncDirectionAck, Error> {
        let socket_bound = self.socket.is_some();
        let ws_allowed = socket_bound
            || (matches!(op,Mutation::Update(v) if v.connect)
                && self.retry_ws.is_none_or(|t| Instant::now() >= t));
        let ack = if ws_allowed {
            match self.ws(client, s, op) {
                Ok(ack) => Ok(ack),
                Err(Error::Protocol(e)) => {
                    if !socket_bound {
                        self.socket = None;
                    }
                    Err(Error::Protocol(e))
                }
                Err(_) => {
                    self.socket = None;
                    self.retry_ws = Some(Instant::now() + WS_RETRY);
                    self.http(client, s, op)
                }
            }
        } else {
            self.http(client, s, op)
        };
        let ack = ack?;
        if ack.device_id != s.state.device_id
            || ack.session_id != op.id()
            || ack.version != op.version()
            || ack.revoked != matches!(op, Mutation::Revoke(_))
            || !valid_uuid(&ack.session_id)
            || ack.server_time < 0
        {
            return Err(Error::InvalidProfile);
        }
        Ok(ack)
    }
    fn http(
        &self,
        client: &Client,
        s: &Persisted,
        op: &Mutation,
    ) -> Result<SyncDirectionAck, Error> {
        let url = client.direction_url(s)?;
        let req = match op {
            Mutation::Update(v) => client.raw_bearer(client.http.put(url), s).json(v),
            Mutation::Revoke(v) => client.raw_bearer(client.http.delete(url), s).json(v),
        };
        Client::json(Client::perform(req)?)
    }
    fn ws(
        &mut self,
        client: &Client,
        s: &Persisted,
        op: &Mutation,
    ) -> Result<SyncDirectionAck, Error> {
        if self.socket.is_none() {
            self.socket = Some(Socket::connect(client, s)?);
        }
        let socket = self.socket.as_mut().ok_or(Error::InvalidProfile)?;
        socket.stream.get_mut().sock.deadline = Instant::now() + CONTROL_TIMEOUT;
        let text = serde_json::to_string(&op.frame())?;
        socket
            .stream
            .send(Message::Text(text.into()))
            .map_err(ws_error)?;
        // A bounded frame count and one stream-level deadline cover ping storms
        // and slow fragments; neither can extend the operation indefinitely.
        for _ in 0..16 {
            match socket.stream.read().map_err(ws_error)? {
                Message::Text(text) => match serde_json::from_str::<DirectionFrame>(&text)? {
                    DirectionFrame::SyncDirectionAck(v) => return Ok(v),
                    DirectionFrame::SyncDirectionError(v) => return Err(Error::Protocol(v)),
                    _ => return Err(Error::InvalidProfile),
                },
                Message::Ping(_) => socket.stream.flush().map_err(ws_error)?,
                Message::Pong(_) => {}
                _ => return Err(Error::InvalidProfile),
            }
        }
        Err(Error::InvalidProfile)
    }
    fn fence_if_terminal(&mut self, error: &Error) {
        let rejection = match error {
            Error::Status(code @ (401 | 403 | 426)) => Rejection::Http(*code),
            Error::Protocol(e)
                if matches!(
                    e.code,
                    DirectionErrorCode::VersionStale
                        | DirectionErrorCode::SessionRevoked
                        | DirectionErrorCode::Unauthenticated
                        | DirectionErrorCode::DeviceMismatch
                        | DirectionErrorCode::ProtocolUnsupported
                ) =>
            {
                Rejection::Protocol(e.clone())
            }
            _ => return,
        };
        self.blocked = Some(rejection);
        self.pending.clear();
        self.socket = None;
    }
    fn is_current(&self, id: &str) -> bool {
        self.blocked.is_none()
            && self.active.as_ref().is_some_and(|v| {
                v.report.session_id == id && self.desired == Some(policy_of(&v.report))
            })
    }
    pub fn finish_request<T>(
        &mut self,
        authority: &Authority,
        result: Result<T, Error>,
    ) -> Result<T, Error> {
        if authority.generation != self.generation || !self.is_current(&authority.session_id) {
            return Err(Error::SessionSuperseded);
        }
        if let Err(error) = &result {
            self.data_error(error);
        }
        result
    }

    fn data_error(&mut self, error: &Error) {
        self.fence_if_terminal(error);
        if matches!(error, Error::Protocol(e) if e.code == DirectionErrorCode::SessionOffline) {
            if let Some(active) = &mut self.active {
                active.reported = None;
            }
        }
    }
}

fn next_version(version: u64) -> Result<u64, Error> {
    version
        .checked_add(1)
        .filter(|v| *v <= MAX_DIRECTION_VERSION)
        .ok_or(Error::InvalidProfile)
}
fn revoked() -> Error {
    Error::Protocol(SyncDirectionError {
        code: DirectionErrorCode::SessionRevoked,
        version: None,
        minimum_protocol_version: None,
    })
}
fn stale(version: u64) -> Error {
    Error::Protocol(SyncDirectionError {
        code: DirectionErrorCode::VersionStale,
        version: Some(version),
        minimum_protocol_version: None,
    })
}
fn ws_error(error: tungstenite::Error) -> Error {
    Error::Io(io::Error::other(error))
}

struct DeadlineStream {
    tcp: TcpStream,
    deadline: Instant,
}
impl DeadlineStream {
    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|v| !v.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "control operation timed out"))
    }
}
impl Read for DeadlineStream {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.tcp.set_read_timeout(Some(self.remaining()?))?;
        self.tcp.read(b)
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.tcp.set_write_timeout(Some(self.remaining()?))?;
        self.tcp.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.set_write_timeout(Some(self.remaining()?))?;
        self.tcp.flush()
    }
}
struct Socket {
    stream: WebSocket<StreamOwned<ClientConnection, DeadlineStream>>,
}
impl Socket {
    fn connect(client: &Client, s: &Persisted) -> Result<Self, Error> {
        let mut url = client.url("api/ws")?;
        url.set_scheme("wss").map_err(|_| Error::InvalidUrl)?;
        let host = url.host_str().ok_or(Error::InvalidUrl)?;
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        // Reuse the authenticated HTTPS discovery's address. Performing another
        // blocking system DNS lookup here would escape the control deadline.
        // Proxy-only connections may fail WSS and use the identical HTTP retry.
        let address = client
            .address
            .lock()
            .map_err(|_| Error::InvalidProfile)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "HTTPS peer address unavailable",
                )
            })?;
        let tcp = TcpStream::connect_timeout(&address, CONTROL_TIMEOUT)?;
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::InvalidProfile)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        if client.insecure {
            config
                .dangerous()
                .set_certificate_verifier(Arc::new(UntrustedCertificates { provider }));
        }
        let name = rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| Error::InvalidUrl)?;
        let tls = ClientConnection::new(Arc::new(config), name)
            .map_err(|e| Error::Io(io::Error::other(e)))?;
        let tls = StreamOwned::new(tls, DeadlineStream { tcp, deadline });
        let mut request = url.as_str().into_client_request().map_err(ws_error)?;
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}:{}", s.state.device_id, s.token)
                .parse()
                .map_err(|_| Error::InvalidProfile)?,
        );
        request.headers_mut().insert(
            "x-rcs-protocol",
            "3".parse().map_err(|_| Error::InvalidProfile)?,
        );
        let config = WebSocketConfig::default()
            .read_buffer_size(8192)
            .write_buffer_size(4096)
            .max_write_buffer_size(16384)
            .max_message_size(Some(4096))
            .max_frame_size(Some(4096));
        let (stream, response) =
            tungstenite::client::client_with_config(request, tls, Some(config))
                .map_err(|e| Error::Io(io::Error::other(e)))?;
        Client::require_protocol(response.headers())?;
        Ok(Self { stream })
    }
}
// The existing explicit insecure test/self-signed option applies equally to
// HTTPS and WSS. Even here, TLS handshake signatures are cryptographically checked.
#[derive(Debug)]
struct UntrustedCertificates {
    provider: Arc<rustls::crypto::CryptoProvider>,
}
impl rustls::client::danger::ServerCertVerifier for UntrustedCertificates {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn active(id: &str) -> Control {
        Control {
            desired: Some(Policy {
                direction: SyncDirection::Bidirectional,
                paused: false,
            }),
            active: Some(Active {
                report: SyncDirectionUpdate {
                    session_id: id.into(),
                    version: 7,
                    direction: SyncDirection::Bidirectional,
                    paused: false,
                    connect: false,
                },
                reported: Some(Instant::now()),
            }),
            ..Control::default()
        }
    }
    fn protocol(code: DirectionErrorCode) -> Error {
        Error::Protocol(SyncDirectionError {
            code,
            version: Some(7),
            minimum_protocol_version: None,
        })
    }
    #[test]
    fn stale_inflight_error_cannot_fence_a_newer_session() {
        let mut c = active("new-session");
        let old = Authority {
            session_id: "old-session".into(),
            generation: 0,
        };
        let new = Authority {
            session_id: "new-session".into(),
            generation: 0,
        };
        assert!(matches!(
            c.finish_request::<()>(&old, Err(protocol(DirectionErrorCode::SessionRevoked))),
            Err(Error::SessionSuperseded)
        ));
        assert!(matches!(
            c.finish_request(&old, Ok(())),
            Err(Error::SessionSuperseded)
        ));
        assert!(c.is_current("new-session"));
        assert!(c.blocked.is_none());
        assert!(matches!(
            c.finish_request::<()>(&new, Err(protocol(DirectionErrorCode::SessionRevoked))),
            Err(Error::Protocol(_))
        ));
        assert!(
            c.blocked.is_some(),
            "a real current-session revocation must remain terminal"
        );
    }
    #[test]
    fn offline_lease_retains_policy_for_fresh_cas_report_without_retrying_old_data() {
        let mut c = active("session");
        c.data_error(&protocol(DirectionErrorCode::SessionOffline));
        assert!(c.is_current("session"));
        assert!(c.active.as_ref().unwrap().reported.is_none());
        assert!(c.blocked.is_none());
        assert_eq!(c.desired.unwrap().direction, SyncDirection::Bidirectional);
        assert!(c.pending.is_empty());
    }

    #[test]
    fn paused_then_resumed_policy_rejects_a_reply_from_before_the_pause() {
        let mut c = active("session");
        let old = Authority {
            session_id: "session".into(),
            generation: 0,
        };
        let before = c.desired.unwrap();
        c.select(Some(Policy {
            paused: true,
            ..before
        }));
        c.select(Some(before));
        assert!(c.is_current("session"));
        assert!(matches!(
            c.finish_request(&old, Ok(())),
            Err(Error::SessionSuperseded)
        ));
    }

    #[test]
    fn foreground_recheck_preserves_a_terminal_rejection_observed_by_a_worker() {
        let client = Client::new(
            "https://127.0.0.1:1",
            "fixture".into(),
            "fixture".into(),
            true,
        )
        .unwrap();
        let mut c = active("session");
        let s = Persisted {
            server: "https://127.0.0.1:1".into(),
            token: String::new(),
            paired: true,
            state: state::State::new(String::new(), String::new(), 0),
            inbox: None,
        };
        c.data_error(&protocol(DirectionErrorCode::Unauthenticated));
        assert!(
            matches!(c.ensure(&client, &s, false), Err(Error::Protocol(e))
            if e.code == DirectionErrorCode::Unauthenticated)
        );
    }

    #[test]
    fn a_late_winning_write_is_only_adopted_if_it_matches_a_local_attempt() {
        let mut c = active("session");
        let original = c.active.as_ref().unwrap().report.clone();
        let earlier = SyncDirectionUpdate {
            direction: SyncDirection::ReceiveOnly,
            version: 8,
            ..original
        };
        let later = SyncDirectionUpdate {
            paused: true,
            ..earlier.clone()
        };
        c.select(Some(policy_of(&later)));
        c.pending = vec![Mutation::Update(earlier), Mutation::Update(later)];
        let mut status = SyncDirectionStatus {
            device_id: "fixture".into(),
            session_id: Some("other-session".into()),
            version: 8,
            direction: Some(SyncDirection::ReceiveOnly),
            paused: false,
            updated_at: None,
            expires_at: None,
            revoked: false,
        };
        assert!(!c.accept_witness(&status));
        status.session_id = Some("session".into());
        assert!(c.accept_witness(&status));
        assert_eq!(c.active.as_ref().unwrap().report.version, 8);
        assert!(c.desired.unwrap().paused);
        assert!(!c.is_current("session"));
    }

    #[test]
    fn ready_websocket_retry_does_not_replace_an_acknowledged_http_session() {
        let client = Client::new(
            "https://127.0.0.1:1",
            "fixture".into(),
            "fixture".into(),
            true,
        )
        .unwrap();
        let mut c = active("http-session");
        c.retry_ws = Some(Instant::now());
        let s = Persisted {
            server: "https://127.0.0.1:1".into(),
            token: String::new(),
            paired: true,
            state: state::State::new(String::new(), String::new(), 0),
            inbox: None,
        };
        assert_eq!(c.ensure(&client, &s, false).unwrap(), "http-session");
        c.active.as_mut().unwrap().reported = None;
        let Some(Mutation::Update(renewal)) = c.plan(&client, &s).unwrap() else {
            panic!("renewal expected")
        };
        assert_eq!(renewal.session_id, "http-session");
        assert_eq!(renewal.version, 8);
        assert!(!renewal.connect);
    }
}

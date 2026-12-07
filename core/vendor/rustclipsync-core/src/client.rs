//! HTTPS transport for RustClipSync. It never follows redirects.
use std::{
    io::{self, Read},
    net::SocketAddr,
    sync::Mutex,
    time::Duration,
};

use reqwest::blocking::{Client as Http, RequestBuilder, Response};
use reqwest::header::HeaderMap;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use url::Url;

use crate::{
    control::{Authority, Control},
    direction::{
        DirectionErrorCode, SyncDirection, SyncDirectionError, SyncDirectionStatus,
        MAX_DIRECTION_VERSION, PROTOCOL_VERSION,
    },
    state::{Ack, Message, Outbox, Persisted},
    Error, MAX_TEXT_BYTES,
};

const MAX_META: u64 = 16 * 1024;

pub struct Client {
    pub(crate) base: Url,
    user: String,
    password: String,
    pub(crate) http: Http,
    pub(crate) insecure: bool,
    pub(crate) control: Mutex<Control>,
    pub(crate) address: Mutex<Option<SocketAddr>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub epoch: String,
    pub ack_revision: u64,
    pub current_revision: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteState {
    pub epoch: String,
    pub revision: u64,
    pub ack_revision: u64,
    pub delivery_revision: Option<u64>,
    pub message_id: Option<String>,
    pub source_device_id: Option<String>,
    pub size: Option<u64>,
    pub sensitive: Option<bool>,
}

impl RemoteState {
    pub fn message(&self) -> Option<Message> {
        Some(Message {
            id: self.message_id.clone()?,
            revision: self.delivery_revision?,
            source_device_id: self.source_device_id.clone()?,
            sensitive: self.sensitive?,
        })
    }
    fn validate(self) -> Result<Self, Error> {
        let all_empty = self.delivery_revision.is_none()
            && self.message_id.is_none()
            && self.source_device_id.is_none()
            && self.size.is_none()
            && self.sensitive.is_none();
        let delivery_valid = self
            .delivery_revision
            .is_some_and(|n| n > 0 && n <= self.revision)
            && self.message_id.as_deref().is_some_and(valid_uuid)
            && self.source_device_id.as_deref().is_some_and(valid_uuid)
            && self.size.is_some_and(|n| n <= MAX_TEXT_BYTES as u64)
            && self.sensitive.is_some();
        if !valid_uuid(&self.epoch)
            || self.ack_revision > self.revision
            || (!all_empty && !delivery_valid)
        {
            return Err(Error::InvalidProfile);
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    epoch: String,
    revision: u64,
    message_id: String,
}

#[derive(Deserialize)]
struct Cancellation {
    state: String,
    revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Acknowledged {
    ack_revision: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Register<'a> {
    device_id: &'a str,
    device_token: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Acknowledge<'a> {
    epoch: &'a str,
    revision: u64,
    message_id: &'a str,
    result: &'a str,
}

impl Client {
    pub fn new(base: &str, user: String, password: String, insecure: bool) -> Result<Self, Error> {
        let mut base = Url::parse(base).map_err(|_| Error::InvalidUrl)?;
        if base.scheme() != "https"
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(Error::InvalidUrl);
        }
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let http = Http::builder()
            .user_agent(concat!("rustclipsync-core/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
            .danger_accept_invalid_certs(insecure)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            base,
            user,
            password,
            http,
            insecure,
            control: Mutex::new(Control::default()),
            address: Mutex::new(None),
        })
    }

    pub(crate) fn url(&self, path: &str) -> Result<Url, Error> {
        self.base.join(path).map_err(|_| Error::InvalidUrl)
    }
    pub(crate) fn raw_bearer(
        &self,
        request: RequestBuilder,
        session: &Persisted,
    ) -> RequestBuilder {
        request
            .header("x-rcs-protocol", "3")
            .bearer_auth(format!("{}:{}", session.state.device_id, session.token))
    }
    fn bearer(
        &self,
        request: RequestBuilder,
        session: &Persisted,
        refresh: bool,
    ) -> Result<(RequestBuilder, Authority), Error> {
        let authority = self
            .control
            .lock()
            .map_err(|_| Error::InvalidProfile)?
            .authorize(self, session, refresh)?;
        Ok((
            self.raw_bearer(request, session)
                .header("x-rcs-sync-session", &authority.session_id),
            authority,
        ))
    }
    pub(crate) fn perform(request: RequestBuilder) -> Result<Response, Error> {
        let response = request.send()?;
        let status = response.status();
        // An intermediary can answer before the sync server sees the request.
        // Preserve its status and avoid interpreting its headers or error body.
        if status.is_server_error() {
            return Err(Error::Status(status.as_u16()));
        }
        let protocol = Self::require_protocol(response.headers());
        if status.as_u16() == 426 {
            if let Ok(error) = Self::json::<SyncDirectionError>(response) {
                if error.code == DirectionErrorCode::ProtocolUnsupported {
                    return Err(Error::Protocol(error));
                }
            }
            protocol?;
            return Err(unexpected_response());
        }
        protocol?;
        if !status.is_success() {
            let bytes = Self::bytes(response, MAX_META)?;
            if let Ok(error) = serde_json::from_slice::<SyncDirectionError>(&bytes) {
                return Err(Error::Protocol(error));
            }
            return Err(Error::Status(status.as_u16()));
        }
        Ok(response)
    }
    pub(crate) fn require_protocol(headers: &HeaderMap) -> Result<(), Error> {
        match headers.get("x-rcs-protocol").and_then(|v| v.to_str().ok()) {
            Some("3") => Ok(()),
            Some(version) if version.parse::<u32>().is_ok_and(|n| n != PROTOCOL_VERSION) => {
                Err(Error::Protocol(SyncDirectionError {
                    code: DirectionErrorCode::ProtocolUnsupported,
                    version: None,
                    minimum_protocol_version: None,
                }))
            }
            _ => Err(unexpected_response()),
        }
    }
    fn perform_data<T>(
        &self,
        request: RequestBuilder,
        authority: &Authority,
        decode: impl FnOnce(Response) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let result = Self::perform(request).and_then(decode);
        self.control
            .lock()
            .map_err(|_| Error::InvalidProfile)?
            .finish_request(authority, result)
    }
    pub(crate) fn direction_url(&self, s: &Persisted) -> Result<Url, Error> {
        if !valid_uuid(&s.state.device_id) {
            return Err(Error::InvalidProfile);
        }
        self.url(&format!("api/devices/{}/sync-direction", s.state.device_id))
    }
    /// Read direction without activating it or extending its lifetime.
    pub fn direction_status(&self, s: &Persisted) -> Result<SyncDirectionStatus, Error> {
        let request = self.raw_bearer(self.http.get(self.direction_url(s)?), s);
        let response = Self::perform(request)?;
        if let Some(address) = response.remote_addr() {
            *self.address.lock().map_err(|_| Error::InvalidProfile)? = Some(address);
        }
        let status: SyncDirectionStatus = Self::json(response)?;
        if status.device_id != s.state.device_id
            || status.version > MAX_DIRECTION_VERSION
            || status
                .session_id
                .as_deref()
                .is_some_and(|id| !valid_uuid(id))
        {
            return Err(Error::InvalidProfile);
        }
        Ok(status)
    }
    /// Select direction and pause. Unpaired identities only update local settings.
    ///
    /// # Errors
    /// Returns protocol or bounded transport failures; the new local policy remains selected.
    pub fn set_sync_direction(
        &self,
        s: &Persisted,
        direction: SyncDirection,
        paused: bool,
    ) -> Result<(), Error> {
        self.control
            .lock()
            .map_err(|_| Error::InvalidProfile)?
            .configure(self, s, direction, paused)
    }
    /// Ensure the selected direction has been acknowledged before data access.
    pub fn ensure_sync_direction(&self, s: &Persisted) -> Result<(), Error> {
        self.control
            .lock()
            .map_err(|_| Error::InvalidProfile)?
            .ensure(self, s, false)
            .map(|_| ())
    }
    /// Revoke the current direction on explicit logout, retaining device pairing.
    ///
    /// # Errors
    /// Network failures mean revocation is unconfirmed; hosts must show that result.
    pub fn revoke_sync_direction(&self, s: &Persisted) -> Result<(), Error> {
        self.control
            .lock()
            .map_err(|_| Error::InvalidProfile)?
            .revoke(self, s)
    }
    fn bytes(response: Response, limit: u64) -> Result<Vec<u8>, Error> {
        if response.content_length().is_some_and(|n| n > limit) {
            return Err(Error::TooLarge);
        }
        let mut bytes = Vec::new();
        response.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(Error::TooLarge);
        }
        Ok(bytes)
    }
    pub(crate) fn json<T: DeserializeOwned>(response: Response) -> Result<T, Error> {
        Ok(serde_json::from_slice(&Self::bytes(response, MAX_META)?)?)
    }

    pub fn register(&self, session: &Persisted) -> Result<Registration, Error> {
        if !valid_uuid(&session.state.device_id) || !valid_token(&session.token) {
            return Err(Error::InvalidProfile);
        }
        let request = self
            .http
            .post(self.url("api/devices")?)
            .header("x-rcs-protocol", "3")
            .basic_auth(&self.user, Some(&self.password))
            .json(&Register {
                device_id: &session.state.device_id,
                device_token: &session.token,
            });
        let response: Registration = Self::json(Self::perform(request)?)?;
        if !valid_uuid(&response.epoch) || response.ack_revision > response.current_revision {
            return Err(Error::InvalidProfile);
        }
        Ok(response)
    }

    pub fn state(&self, session: &Persisted) -> Result<RemoteState, Error> {
        let (request, authority) =
            self.bearer(self.http.get(self.url("api/state")?), session, false)?;
        self.perform_data(request, &authority, |response| {
            Self::json::<RemoteState>(response)?.validate()
        })
    }

    pub fn changes(&self, session: &Persisted) -> Result<Option<RemoteState>, Error> {
        if !valid_uuid(&session.state.epoch) {
            return Err(Error::InvalidProfile);
        }
        let (request, authority) =
            self.bearer(self.http.get(self.url("api/changes")?), session, true)?;
        let request = request
            .query(&[
                ("epoch", session.state.epoch.as_str()),
                ("after", &session.state.cursor.to_string()),
            ])
            .timeout(Duration::from_secs(30));
        self.perform_data(request, &authority, |response| {
            if response.status().as_u16() == 204 {
                Ok(None)
            } else {
                Ok(Some(Self::json::<RemoteState>(response)?.validate()?))
            }
        })
    }

    pub fn content(&self, session: &Persisted, message: &Message) -> Result<String, Error> {
        if !valid_uuid(&message.id) {
            return Err(Error::InvalidProfile);
        }
        let (request, authority) = self.bearer(
            self.http
                .get(self.url(&format!("api/messages/{}/content", message.id))?),
            session,
            false,
        )?;
        self.perform_data(request, &authority, |response| {
            String::from_utf8(Self::bytes(response, MAX_TEXT_BYTES as u64)?)
                .map_err(|_| Error::InvalidProfile)
        })
    }

    pub fn send(&self, session: &Persisted, outbox: &Outbox) -> Result<u64, Error> {
        self.send_if_current(session, outbox, &|| true)?
            .ok_or(Error::SessionSuperseded)
    }

    pub(crate) fn send_if_current(
        &self,
        session: &Persisted,
        outbox: &Outbox,
        still_current: &dyn Fn() -> bool,
    ) -> Result<Option<u64>, Error> {
        if !valid_uuid(&outbox.copy.id) || !valid_uuid(&session.state.epoch) {
            return Err(Error::InvalidProfile);
        }
        if outbox.copy.text.len() > MAX_TEXT_BYTES {
            return Err(Error::TooLarge);
        }
        let (request, authority) = self.bearer(
            self.http
                .put(self.url(&format!("api/messages/{}", outbox.copy.id))?),
            session,
            false,
        )?;
        let request = request
            .header("x-rcs-epoch", &session.state.epoch)
            .header("x-rcs-base-revision", outbox.base_revision)
            .header(
                "x-rcs-sensitive",
                if outbox.copy.sensitive { "1" } else { "0" },
            )
            .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(outbox.copy.text.clone());
        if !still_current() {
            return Ok(None);
        }
        let response: Commit = self.perform_data(request, &authority, Self::json)?;
        if response.epoch != session.state.epoch
            || response.message_id != outbox.copy.id
            || response.revision <= outbox.base_revision
        {
            return Err(Error::InvalidProfile);
        }
        Ok(Some(response.revision))
    }

    /// None means cancelled; Some is the revision already committed.
    pub fn cancel(&self, session: &Persisted, outbox: &Outbox) -> Result<Option<u64>, Error> {
        if !valid_uuid(&outbox.copy.id) || !valid_uuid(&session.state.epoch) {
            return Err(Error::InvalidProfile);
        }
        let request = self
            .raw_bearer(
                self.http
                    .delete(self.url(&format!("api/messages/{}", outbox.copy.id))?),
                session,
            )
            .header("x-rcs-epoch", &session.state.epoch);
        let response: Cancellation = Self::json(Self::perform(request)?)?;
        match (response.state.as_str(), response.revision) {
            ("cancelled", None) => Ok(None),
            ("committed", Some(revision)) if revision > outbox.base_revision => Ok(Some(revision)),
            _ => Err(Error::InvalidProfile),
        }
    }

    pub fn acknowledge(&self, session: &Persisted, ack: &Ack) -> Result<(), Error> {
        if !valid_uuid(&ack.id)
            || !valid_uuid(&session.state.epoch)
            || !matches!(ack.result.as_str(), "self" | "skipped" | "applied")
        {
            return Err(Error::InvalidProfile);
        }
        let (request, authority) =
            self.bearer(self.http.post(self.url("api/ack")?), session, false)?;
        let request = request.json(&Acknowledge {
            epoch: &session.state.epoch,
            revision: ack.revision,
            message_id: &ack.id,
            result: &ack.result,
        });
        let response: Acknowledged = self.perform_data(request, &authority, Self::json)?;
        if response.ack_revision < ack.revision {
            return Err(Error::InvalidProfile);
        }
        Ok(())
    }
}

fn unexpected_response() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::InvalidData,
        "unrecognized synchronization server response",
    ))
}

pub(crate) fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            14 => c == b'4',
            19 => matches!(c, b'8' | b'9' | b'a' | b'b'),
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
        })
}
fn valid_token(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    fn fixture_response(status: u16, header: &str, body: &str) -> Result<Response, Error> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let reply = format!(
            "HTTP/1.1 {status} Fixture\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            socket.write_all(reply.as_bytes()).unwrap();
        });
        let client = Http::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let result = Client::perform(client.get(format!("http://{address}/")));
        worker.join().unwrap();
        result
    }

    #[test]
    fn gateway_failure_retains_its_status_even_without_a_protocol_header() {
        for status in [502, 503, 504, 530] {
            assert!(
                matches!(fixture_response(status, "", "gateway unavailable"), Err(Error::Status(n)) if n == status),
                "gateway status {status} must be retryable"
            );
        }
        assert!(matches!(
            fixture_response(
                530,
                "X-RCS-Protocol: 3\r\n",
                r#"{"code":"PROTOCOL_UNSUPPORTED"}"#
            ),
            Err(Error::Status(530))
        ));
    }

    #[test]
    fn only_explicit_protocol_mismatch_is_reported_as_an_upgrade() {
        let error = fixture_response(
            426,
            "",
            r#"{"code":"PROTOCOL_UNSUPPORTED","minimumProtocolVersion":4}"#,
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::Protocol(e) if e.code == DirectionErrorCode::ProtocolUnsupported && e.minimum_protocol_version == Some(4))
        );
        assert!(matches!(
            fixture_response(200, "X-RCS-Protocol: 2\r\n", "{}"),
            Err(Error::Protocol(e)) if e.code == DirectionErrorCode::ProtocolUnsupported
        ));
        for (status, header) in [(200, ""), (200, "X-RCS-Protocol: invalid\r\n"), (426, "")] {
            assert!(
                matches!(fixture_response(status, header, "foreign response"), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData)
            );
        }
        assert!(matches!(
            fixture_response(401, "X-RCS-Protocol: 3\r\n", r#"{"code":"UNAUTHENTICATED"}"#),
            Err(Error::Protocol(e)) if e.code == DirectionErrorCode::Unauthenticated
        ));
    }

    #[test]
    fn accepts_only_canonical_v4_ids_and_safe_urls() {
        assert!(valid_uuid(&crate::state::random_uuid().unwrap()));
        assert!(!valid_uuid("00000000-0000-1000-8000-000000000000"));
        assert!(Client::new("https://example.test/base", "a".into(), "b".into(), false).is_ok());
        for url in [
            "http://example.test",
            "https://user@example.test",
            "https://example.test/?x=1",
        ] {
            assert!(Client::new(url, "a".into(), "b".into(), false).is_err());
        }
    }
}

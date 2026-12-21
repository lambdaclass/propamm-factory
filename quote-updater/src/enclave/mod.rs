//! Running inside an enclave: a compartment the host's own root cannot read or change (an
//! AWS Nitro enclave, for one), whose only connection is a channel to the host. Everything
//! the run needs crosses that channel at boot, and everything it must keep crosses it back,
//! unreadable or unforgeable by the host.
//!
//! Two things differ from platform to platform, and each is a trait with one implementation
//! per platform, chosen by `kind` in the enclave file:
//!
//! - [`SecretRelease`]: how the secrets the host hands in, encrypted, are decrypted by a key
//!   service that releases them only to this exact program, as the platform proves it.
//!   Shipped: `aws-nitro-kms` ([`aws_nitro`], behind the `aws-nitro` feature).
//! - [`HostLink`]: how the run reaches its host, and whatever the platform needs for the
//!   run's other connections. Shipped: `vsock` ([`vsock`], Linux only), with the tunnels a
//!   compartment without a network needs.
//!
//! Everything else is the same everywhere. The sequence, driven by `--enclave <file>`
//! (the file is part of the image, so the host cannot change it):
//!
//! 1. The link waits for the host, and the host's boot helper sends one
//!    [`protocol::HostMessage::Boot`]: credentials for the key service, every secret as
//!    ciphertext, the config sealed under one of those secrets, and the backoffice's
//!    certificate.
//! 2. The release decrypts the secrets, which are installed as the process's secrets
//!    ([`crate::secrets`]), so the config's `key_env` names and every other secret name
//!    resolve as they would from an environment.
//! 3. The config is opened ([`seal`]) and written to `--config`, and the run proceeds as it
//!    does anywhere else.
//! 4. For the rest of the run the link carries log lines out, the re-sealed config out
//!    after every committed change, and shutdown requests in, since nothing outside may be
//!    able to send the process a signal. A reload request is taken too, and ignored with a
//!    warning, as SIGHUP is: the config is read once.

#[cfg(feature = "aws-nitro")]
pub mod aws_nitro;
pub mod protocol;
pub mod seal;
#[cfg(target_os = "linux")]
pub mod vsock;

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use base64::Engine;
use eyre::{Result, WrapErr, ensure, eyre};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Notify, mpsc, watch},
};

use protocol::{Credentials, HostMessage, RunMessage, read_body, write_frame};

/// The secret the config is sealed under: 32 bytes as hex, released at boot like every
/// other.
pub const SEAL_KEY_SECRET: &str = "CONFIG_SEAL_KEY";

/// How the secrets the host hands in are decrypted: by a key service that releases them
/// only to this program, as proven by the platform it runs on.
pub trait SecretRelease: Send + Sync {
    /// The plaintext of every `(name, ciphertext)`, in the same order. The name is handed
    /// over so the release can hold the key service to it: the host chooses which
    /// ciphertext it sends under which name, and a ciphertext must open only under the
    /// name it was made for.
    fn release<'a>(
        &'a self,
        credentials: &'a Credentials,
        secrets: &'a [(String, Vec<u8>)],
    ) -> BoxFuture<'a, Result<Vec<Vec<u8>>>>;
}

/// How the run reaches its host: sets up what the platform needs for the run's own
/// connections, then waits for the host's boot helper and answers with that connection.
pub trait HostLink: Send + Sync {
    /// The connection to the host, once it has connected.
    fn accept(&self) -> BoxFuture<'_, Result<Stream>>;
}

/// One connection to the host, whatever carries it.
pub type Stream = Pin<Box<dyn Connection>>;

/// The two traits a [`Stream`] needs, as one for the trait object.
pub trait Connection: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> Connection for T {}

/// The enclave file, as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    link: LinkKind,
    release: ReleaseKind,
    backoffice: Option<RawBackoffice>,
}

/// Which [`HostLink`] this run uses, and its settings.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum LinkKind {
    /// A vsock to the host: what an AWS Nitro enclave has, and nothing else.
    Vsock {
        /// The port the host's boot helper connects to.
        port: u32,
        /// Outbound tunnels: how the run reaches anything at all.
        #[serde(default)]
        forward: Vec<Forward>,
        /// Inbound tunnels: how the backoffice and the metrics scrape are reached.
        #[serde(default)]
        accept: Vec<Accept>,
    },
    /// The tests' link, which never connects: a run that stays in its boot.
    #[cfg(test)]
    Silent {},
}

/// Which [`SecretRelease`] this run uses, and its settings.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ReleaseKind {
    /// AWS KMS, against an AWS Nitro enclave's attestation document.
    AwsNitroKms {
        /// The region the KMS key lives in.
        region: String,
        /// The KMS key's full ARN. Every decrypt names it, so a ciphertext under any other
        /// key (one the host made itself, in its own account or this one) is refused by
        /// KMS rather than opened.
        key_id: String,
        /// Where KMS is reached, when not its public endpoint.
        #[serde(default)]
        endpoint: Option<String>,
    },
    /// The tests' release, which opens nothing: what the plaintext is, it hands back.
    #[cfg(test)]
    Plain {},
}

/// A loopback address inside, piped to a vsock port on the host, where a proxy dials the
/// real destination.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forward {
    /// The loopback address to listen on.
    pub listen: SocketAddr,
    /// The context id to connect to (the host is `3`).
    pub cid: u32,
    /// The vsock port there.
    pub port: u32,
}

/// A vsock port accepted on, piped to an address inside.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accept {
    /// The vsock port.
    pub port: u32,
    /// The address inside it is piped to.
    pub to: SocketAddr,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackoffice {
    key_secret: String,
    hosts: Vec<String>,
    google: RawGoogle,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGoogle {
    client_id: String,
    #[serde(default)]
    allowed_domains: Vec<String>,
    #[serde(default)]
    allowed_accounts: Vec<String>,
}

/// How the backoffice is reached in an enclave: HTTPS that ends in here, with the
/// certificate the host hands in and a key only KMS releases, and Google sign-in checked in
/// here. The same `tls.rs` and `auth.rs` a run outside an enclave uses with its flags; inside
/// one they are set here instead, in the file the image is built with, so the host that
/// carries the connections has no say in either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackofficeSettings {
    /// The secret holding the PEM private key of the certificate the host hands in.
    pub key_secret: String,
    /// The names the backoffice answers to (`--backoffice-host` outside an enclave): at
    /// least one, the name its certificate is for, since it is reached from outside by name.
    pub hosts: Vec<String>,
    /// The Google OAuth client ID the front end signs in with. No client secret: the
    /// backoffice only checks the ID tokens Google issues for it.
    pub client_id: String,
    /// Google Workspace domains whose accounts may sign in.
    pub allowed_domains: Vec<String>,
    /// Accounts that may sign in, whatever their domain.
    pub allowed_accounts: Vec<String>,
}

impl BackofficeSettings {
    /// Google sign-in for these settings, checked the way the flags are.
    pub(crate) fn google(&self) -> Result<crate::auth::GoogleSignIn> {
        crate::auth::GoogleSignIn::from_flags(
            Some(&self.client_id),
            &self.allowed_domains,
            &self.allowed_accounts,
        )
        .wrap_err("[backoffice.google]")?
        .ok_or_else(|| eyre!("[backoffice.google]: client_id is empty"))
    }

    /// The names the backoffice answers to, checked the way `--backoffice-host` is.
    pub(crate) fn hosts(&self) -> Result<Vec<String>> {
        let hosts = crate::backoffice::parse_hosts(&self.hosts).wrap_err("[backoffice] hosts")?;
        ensure!(
            !hosts.is_empty(),
            "[backoffice] hosts is empty: list the name the backoffice is reached by, the one \
             its certificate is for, or every request to it is refused"
        );
        Ok(hosts)
    }

    /// The backoffice's HTTPS: the certificate the host handed in at boot and its private
    /// key from the secrets KMS released, written as `backoffice.crt` and `backoffice.key`
    /// in `dir` (the enclave's own memory: nothing there reaches the host) and loaded from
    /// there like any certificate. A certificate that is not the key's is refused.
    pub(crate) fn tls(&self, certificate: Option<&str>, dir: &Path) -> Result<crate::tls::Tls> {
        let certificate = certificate.ok_or_else(|| {
            eyre!("the enclave file has a [backoffice], but the host handed in no certificate")
        })?;
        let key = crate::secrets::lookup(&self.key_secret).ok_or_else(|| {
            eyre!(
                "[backoffice] key_secret: {} is not among the secrets",
                self.key_secret
            )
        })?;
        load_tls(certificate, &key, dir)
    }
}

/// [`BackofficeSettings::tls`] once the key is found.
fn load_tls(certificate: &str, key: &str, dir: &Path) -> Result<crate::tls::Tls> {
    let cert_path = dir.join("backoffice.crt");
    let key_path = dir.join("backoffice.key");
    write_private(&cert_path, certificate.as_bytes())?;
    write_private(&key_path, key.as_bytes())?;
    crate::tls::Tls::load(&cert_path, &key_path)
}

/// The enclave file, parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// How the run reaches its host.
    pub link: LinkKind,
    /// How the secrets are decrypted.
    pub release: ReleaseKind,
    /// The backoffice's HTTPS, sign-in and host names, when it is served from inside.
    pub backoffice: Option<BackofficeSettings>,
}

impl Settings {
    /// Reads and parses the file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .wrap_err_with(|| format!("reading {}", path.display()))?;
        Self::parse(&text).wrap_err_with(|| path.display().to_string())
    }

    /// Parses the file's text.
    pub fn parse(text: &str) -> Result<Self> {
        let raw: Raw = toml::from_str(text).wrap_err("enclave file")?;
        match &raw.release {
            ReleaseKind::AwsNitroKms {
                key_id, endpoint, ..
            } => {
                // An ARN names one key in one account; a bare id or an alias would let the
                // decrypt resolve to whatever key the name points at when it runs.
                ensure!(
                    key_id.starts_with("arn:") && key_id.contains(":key/"),
                    "[release] key_id must be the KMS key's full ARN \
                     (arn:aws:kms:<region>:<account>:key/<id>), not an id or an alias"
                );
                if let Some(endpoint) = endpoint {
                    ensure!(
                        endpoint.to_ascii_lowercase().starts_with("https://"),
                        "[release] endpoint must be https://: the request carries the \
                         credentials and the attestation through the host"
                    );
                }
            }
            #[cfg(test)]
            ReleaseKind::Plain {} => {}
        }
        let backoffice = raw.backoffice.map(|b| BackofficeSettings {
            key_secret: b.key_secret,
            hosts: b.hosts,
            client_id: b.google.client_id,
            allowed_domains: b.google.allowed_domains,
            allowed_accounts: b.google.allowed_accounts,
        });
        // Checked with the file, so a [backoffice] nobody could sign in to, or one that
        // would let every Google account in, never boots.
        if let Some(backoffice) = &backoffice {
            backoffice.google()?;
            backoffice.hosts()?;
        }
        Ok(Self {
            link: raw.link,
            release: raw.release,
            backoffice,
        })
    }
}

impl LinkKind {
    /// The link this kind names.
    pub fn build(&self) -> Result<Box<dyn HostLink>> {
        match self {
            #[cfg(target_os = "linux")]
            LinkKind::Vsock {
                port,
                forward,
                accept,
            } => Ok(Box::new(vsock::VsockLink {
                port: *port,
                forward: forward.clone(),
                accept: accept.clone(),
            })),
            #[cfg(not(target_os = "linux"))]
            LinkKind::Vsock { .. } => eyre::bail!("[link] kind = \"vsock\" exists on Linux only"),
            #[cfg(test)]
            LinkKind::Silent {} => Ok(Box::new(tests::SilentLink)),
        }
    }
}

impl ReleaseKind {
    /// The release this kind names, if this build has it.
    pub fn build(&self) -> Result<Box<dyn SecretRelease>> {
        match self {
            #[cfg(feature = "aws-nitro")]
            ReleaseKind::AwsNitroKms {
                region,
                key_id,
                endpoint,
            } => Ok(Box::new(aws_nitro::AwsNitroKms {
                region: region.clone(),
                key_id: key_id.clone(),
                endpoint: endpoint.clone(),
            })),
            #[cfg(not(feature = "aws-nitro"))]
            ReleaseKind::AwsNitroKms { .. } => eyre::bail!(
                "[release] kind = \"aws-nitro-kms\" needs a build with the quote-updater \
                 `aws-nitro` feature"
            ),
            #[cfg(test)]
            ReleaseKind::Plain {} => Ok(Box::new(tests::PlainRelease)),
        }
    }
}

/// The channel to the host for the rest of the run, set once by [`boot`].
static HOST: OnceLock<Host> = OnceLock::new();

/// Raised by [`boot`] and never by [`boot_on`] alone: what the checks that hold only inside
/// an enclave read (the TLS-only rule on a builder or a setting saved later, the Ondo API's
/// https). Separate from [`HOST`] because the tests drive [`boot_on`] in the same process as
/// every other test, whose mock endpoints are plain `ws://127.0.0.1`.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether this process booted inside an enclave.
pub fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Raised when the host asks the run to stop. A value rather than a signal, so the run's own
/// shutdown path takes it whatever trigger the binary set, and one that arrives before the
/// run is listening is still there when it looks.
static SHUTDOWN: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

/// Notified when the host sends a reload request, which the run answers as it answers
/// SIGHUP: with a warning that it is ignored, since the config is read once. Not a SIGHUP
/// itself: a signal reaches the whole process, and a test that drives [`boot_on`] would
/// reach whatever else runs beside it.
static RELOAD: Notify = Notify::const_new();

/// Resolves once the host has asked the run to stop; never outside an enclave. May be
/// listened for before the boot: [`ACTIVE`] is read whenever the request changes, not once,
/// and is raised before the link that carries the request is read.
pub async fn shutdown_requested() {
    let mut asked = SHUTDOWN.subscribe();
    // Err only if the sender is dropped, which a static never is.
    let _ = asked.wait_for(|asked| *asked && active()).await;
}

/// Resolves when the host asks the run to reload; never outside an enclave. Taken beside
/// SIGHUP, and like it only answered with a warning that it is ignored.
pub async fn reload_requested() {
    if !active() {
        return std::future::pending().await;
    }
    RELOAD.notified().await;
}

/// The channel to the host, as the rest of the process uses it.
pub struct Host {
    out: mpsc::UnboundedSender<Outgoing>,
    seal_key: [u8; seal::KEY_LEN],
    /// Lowered the first time a frame fails to reach the host or takes longer than
    /// [`WRITE_TIMEOUT`] to, or the host's end closes. From then on nothing reaches it, so a
    /// save says it was not kept instead of passing.
    up: Arc<AtomicBool>,
}

/// What the writer task is asked to do, in order.
enum Outgoing {
    Frame(RunMessage),
    /// Answered once every frame queued before it has been written.
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// How long [`Host::flush`] waits for the host to take what is queued.
const FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long one frame may take to reach the host before the link is taken for down. A host
/// that keeps its end open but stops reading would otherwise hold the writer forever, while
/// every save made meanwhile was answered as handed over and the queue grew without end.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The channel to the host, if this run booted in an enclave. Gated on [`active`] as well, so
/// a test that drives [`boot_on`] does not route every other test's output and config writes
/// into its channel.
pub fn host() -> Option<&'static Host> {
    if active() { HOST.get() } else { None }
}

/// The longest log line sent to the host, in bytes; the rest is cut. A line quotes whatever
/// its error does, a venue's whole answer included, and a frame over the protocol's bound
/// cannot be sent: this keeps every line far under it, escaped JSON (six bytes for a
/// control character) included.
const MAX_LOG_LINE: usize = 64 * 1024;

/// `line`, cut to [`MAX_LOG_LINE`] bytes on a character boundary, saying how much went.
fn cap_line(line: String) -> String {
    if line.len() <= MAX_LOG_LINE {
        return line;
    }
    let mut end = MAX_LOG_LINE;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} … ({} bytes cut)", &line[..end], line.len() - end)
}

/// The kind of a frame the run sends, as the protocol names it.
fn kind(message: &RunMessage) -> &'static str {
    match message {
        RunMessage::Ready { .. } => "ready",
        RunMessage::Failed { .. } => "failed",
        RunMessage::Log { .. } => "log",
        RunMessage::Config { .. } => "config",
    }
}

/// Writes one frame [`protocol::encode`] made, taking the link for down if it cannot: the
/// host's end is gone, or has not taken the frame in [`WRITE_TIMEOUT`].
async fn deliver<W: AsyncWrite + Unpin>(writer: &mut W, body: &[u8], up: &AtomicBool) {
    let failed = match tokio::time::timeout(WRITE_TIMEOUT, protocol::write_body(writer, body)).await
    {
        Ok(Ok(())) => None,
        Ok(Err(err)) => Some(format!("{err:#}")),
        // Cut off mid-frame, if it had begun: the stream is no longer aligned on a frame, so
        // nothing more is written to it either way.
        Err(_) => Some(format!(
            "the host has not taken a frame in {}s",
            WRITE_TIMEOUT.as_secs()
        )),
    };
    if let Some(why) = failed {
        // The host's end is gone or stuck, and the link is never accepted again: the run goes
        // on without it, quoting does not depend on it, and a save from now on says it was
        // not persisted (`config_written`).
        up.store(false, Ordering::SeqCst);
        // Not `tracing`: the operator layer would route the line back into this channel. A
        // debug console is the one place left.
        #[allow(clippy::print_stderr)]
        {
            eprintln!("the channel to the host is down: {why}");
        }
    }
}

impl Host {
    /// The channel to the host over `writer`, and the task that writes what is sent on it,
    /// in order, for as long as the link is up.
    fn start<W>(mut writer: W, seal_key: [u8; seal::KEY_LEN]) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut pending) = mpsc::unbounded_channel();
        let up = Arc::new(AtomicBool::new(true));
        let writer_up = Arc::clone(&up);
        tokio::spawn(async move {
            while let Some(message) = pending.recv().await {
                match message {
                    Outgoing::Frame(frame) if writer_up.load(Ordering::SeqCst) => {
                        match protocol::encode(&frame) {
                            Ok(body) => deliver(&mut writer, &body, &writer_up).await,
                            // Refused before a byte was written, so the stream is still
                            // aligned and the host still reading: this frame is the run's
                            // mistake, not the link's. It is dropped, and said, and the link
                            // stays up for every frame after it.
                            Err(err) => {
                                let note = RunMessage::Log {
                                    stream: "stderr".to_owned(),
                                    line: format!(
                                        "a {} frame was not sent to the host: {err:#}",
                                        kind(&frame)
                                    ),
                                };
                                if let Ok(body) = protocol::encode(&note) {
                                    deliver(&mut writer, &body, &writer_up).await;
                                }
                            }
                        }
                    }
                    Outgoing::Frame(_) => {}
                    Outgoing::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self { out, seal_key, up }
    }

    /// Sends one log line to the host, every URL in it cut to its scheme and host (see
    /// [`scrub_urls`]) and the line to [`MAX_LOG_LINE`]. Never blocks: the channel is
    /// unbounded and the writer task drains it.
    pub fn log(&self, stream: &str, line: &str) {
        let _ = self.out.send(Outgoing::Frame(RunMessage::Log {
            stream: stream.to_owned(),
            line: cap_line(scrub_urls(line)),
        }));
    }

    /// Waits, at most [`FLUSH_TIMEOUT`], until everything sent so far has been written to
    /// the host: for the last lines before the process exits.
    pub async fn flush(&self) {
        let (done, written) = tokio::sync::oneshot::channel();
        if self.out.send(Outgoing::Flush(done)).is_ok() {
            let _ = tokio::time::timeout(FLUSH_TIMEOUT, written).await;
        }
    }

    /// Seals the config at `path` as it now is and hands it to the host to keep. Called
    /// once a change is committed (`config::persist`), which is applied whatever this
    /// answers: `true` when the sealed config was queued for the host while the link was up,
    /// `false` (and why, on the operator's log) when it could not be, so the change lasts
    /// only until the next restart. Never a refusal: a halt has to take effect even when the
    /// host is gone.
    ///
    /// `true` is not an acknowledgement: the host answers none. A config queued just before
    /// the link fails, or in the [`WRITE_TIMEOUT`] before a host that stopped reading is
    /// given up on, is dropped with the link, and the host keeps the one before it.
    ///
    /// A config whose frame would be over the protocol's bound is `false` too: it cannot be
    /// sent, nor handed back at the next boot, so the host keeps the one before it.
    #[must_use]
    pub fn config_written(&self, path: &Path) -> bool {
        let sealed = std::fs::read(path)
            .wrap_err_with(|| format!("reading {} to seal it", path.display()))
            .and_then(|text| seal::seal(&self.seal_key, &text));
        let why = match sealed {
            Err(err) => format!("{err:#}"),
            Ok(_) if !self.up.load(Ordering::SeqCst) => "the link to the host is down".to_owned(),
            Ok(sealed) => {
                let frame = RunMessage::Config {
                    sealed: base64::engine::general_purpose::STANDARD.encode(sealed),
                };
                // Encoded here as well as by the writer, so a config too large to send is
                // answered as not kept, rather than as queued and then dropped.
                match protocol::encode(&frame) {
                    Ok(_) => {
                        let _ = self.out.send(Outgoing::Frame(frame));
                        return true;
                    }
                    Err(err) => format!("the sealed config is too large to send: {err:#}"),
                }
            }
        };
        tracing::warn!(
            "{} was changed, but NOT persisted to the host ({why}): the change is applied, and \
             will be lost at the next restart of the enclave",
            path.display()
        );
        false
    }
}

/// What a boot leaves behind for the run.
#[derive(Debug)]
pub struct Booted {
    /// The names of the secrets installed.
    pub secrets: Vec<String>,
    /// The backoffice's PEM certificate chain, if the host handed one in.
    pub backoffice_certificate: Option<String>,
}

/// Builds the file's link and release, waits for the host on the link, decrypts the
/// secrets, installs them, writes the opened config to `config_path`, and keeps the
/// channel to the host for the run.
pub async fn boot(settings: &Settings, config_path: &Path) -> Result<Booted> {
    let release = settings.release.build()?;
    let link = settings.link.build()?;
    let stream = link.accept().await?;
    // Before the channel is set, so `host()` answers as soon as it exists. A boot that fails
    // ends the process, so nothing reads this having been raised too early.
    ACTIVE.store(true, Ordering::SeqCst);
    let booted = boot_on(config_path, stream, release.as_ref()).await?;
    // A panic's message goes to stderr, which nothing reads in here: send it where the
    // operator looks, then do what the hook did before.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(host) = host() {
            host.log("stderr", &info.to_string());
        }
        previous(info);
    }));
    Ok(booted)
}

/// [`boot`] on an already connected link, with a given release: what the tests drive over
/// an in-memory connection.
pub async fn boot_on<S>(
    config_path: &Path,
    stream: S,
    release: &dyn SecretRelease,
) -> Result<Booted>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    // Read and parsed into the outcome, so a first frame this build cannot take (a field it
    // does not know, from a newer helper, or one missing) is answered `failed`, with why,
    // like any other refused boot: nothing in an enclave reads the process's stderr.
    let first = match read_body(&mut reader).await {
        Ok(Some(body)) => serde_json::from_slice::<HostMessage>(&body)
            .map_err(|err| eyre!("the boot message does not parse: {err}")),
        Ok(None) => Err(eyre!(
            "the boot helper closed the link before sending anything"
        )),
        Err(err) => Err(err.wrap_err("reading the boot message")),
    };
    let outcome = match first {
        Err(err) => Err(err),
        Ok(HostMessage::Boot {
            credentials,
            secrets,
            config,
            backoffice_certificate,
        }) => install(config_path, &credentials, secrets, config, release)
            .await
            .map(|(names, seal_key)| {
                (
                    Booted {
                        secrets: names,
                        backoffice_certificate,
                    },
                    seal_key,
                )
            }),
        Ok(other) => Err(eyre!(
            "the first message on the link must be boot, not {other:?}"
        )),
    };
    match &outcome {
        Ok((booted, _)) => {
            write_frame(
                &mut writer,
                &RunMessage::Ready {
                    secrets: booted.secrets.clone(),
                },
            )
            .await?;
        }
        Err(err) => {
            let _ = write_frame(
                &mut writer,
                &RunMessage::Failed {
                    message: scrub_urls(&format!("{err:#}")),
                },
            )
            .await;
        }
    }
    let (booted, seal_key) = outcome?;

    let host = Host::start(writer, seal_key);
    let reader_up = Arc::clone(&host.up);
    HOST.set(host)
        .map_err(|_| eyre!("the channel to the host was set up twice"))?;
    tokio::spawn(async move {
        loop {
            // A frame that arrived whole but does not parse (a kind this build does not know,
            // from a newer helper) is skipped: the stream is still aligned on the next frame.
            // Only a broken stream ends the loop, and with it the link: a helper that closed
            // its end is not there to keep the next save either, so it is known now rather
            // than at the next failed write.
            let body = match read_body(&mut reader).await {
                Ok(Some(body)) => body,
                Ok(None) => {
                    reader_up.store(false, Ordering::SeqCst);
                    tracing::warn!("the host closed the link; saves are no longer persisted");
                    break;
                }
                Err(err) => {
                    reader_up.store(false, Ordering::SeqCst);
                    tracing::warn!("the channel to the host is unreadable: {err:#}");
                    break;
                }
            };
            match serde_json::from_slice::<HostMessage>(&body) {
                Ok(HostMessage::Reload) => RELOAD.notify_one(),
                Ok(HostMessage::Shutdown) => {
                    SHUTDOWN.send_replace(true);
                }
                Ok(HostMessage::Boot { .. }) => {
                    tracing::warn!("a second boot message from the host; ignored")
                }
                Err(err) => {
                    tracing::warn!("a message from the host this run cannot read, ignored: {err}")
                }
            }
        }
    });
    Ok(booted)
}

/// `text` with every URL in it cut to its scheme and host, the way the recorder cuts
/// `rpc_url`: a provider's key rides in the path (`/v2/<key>`), the query or the userinfo,
/// and an HTTP client's error quotes the whole URL (`... for url (https://...)`). Applied to
/// everything that crosses to the host, which must not read the config's secrets.
pub fn scrub_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        // The scheme: the letters, digits, `+`, `-` and `.` just before `://`.
        let scheme_start = rest[..at]
            .char_indices()
            .rev()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |(i, c)| i + c.len_utf8());
        // The URL runs to whitespace, a double quote or a bracket that cannot be in one; a
        // closing bracket, a quote or punctuation at its end is the sentence's, not the URL's,
        // and is kept. Not to a single quote: a path may carry one unencoded, and ending
        // there would leave the rest of a key after it in the clear.
        let tail = &rest[at + 3..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '`' | '<' | '>'))
            .unwrap_or(tail.len());
        let token = &tail[..end];
        let kept = token.len()
            - token
                .trim_end_matches([')', ',', '.', ';', ':', '\''])
                .len();
        let url = &rest[scheme_start..at + 3 + end - kept];
        out.push_str(&rest[..scheme_start]);
        if scheme_start == at {
            // `://` with no scheme in front of it is not a URL.
            out.push_str("://");
            rest = tail;
            continue;
        }
        match url::Url::parse(url) {
            Ok(parsed) => match (parsed.host_str(), parsed.port()) {
                (Some(host), Some(port)) => {
                    out.push_str(&format!("{}://{host}:{port}", parsed.scheme()))
                }
                (Some(host), None) => out.push_str(&format!("{}://{host}", parsed.scheme())),
                (None, _) => out.push_str(&format!("{}://<redacted>", parsed.scheme())),
            },
            Err(_) => out.push_str(&format!("{}://<redacted>", &rest[scheme_start..at])),
        }
        out.push_str(&token[token.len() - kept..]);
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Every endpoint the settings and builders name, as `(what, url)` for [`require_tls`],
/// checked once, at startup. `[settings]` cannot change after that, and a builder added or
/// changed later is held to the same rule by `config::validate_builders`.
pub fn named_endpoints(
    rpc_url: &str,
    rpc_ws_url: Option<&str>,
    binance_ws: Option<&str>,
    endpoints: &BTreeMap<String, String>,
    builders: &[crate::config::BuilderConfig],
) -> Vec<(String, String)> {
    let mut urls = vec![("rpc_url".to_owned(), rpc_url.to_owned())];
    if let Some(ws) = rpc_ws_url {
        urls.push(("rpc_ws_url".to_owned(), ws.to_owned()));
    }
    if let Some(binance) = binance_ws {
        urls.push(("binance_ws".to_owned(), binance.to_owned()));
    }
    for (venue, url) in endpoints {
        urls.push((format!("endpoints.{venue}"), url.clone()));
    }
    for builder in builders {
        urls.push((
            format!("builder {}", builder.name),
            builder.endpoint.clone(),
        ));
    }
    urls
}

/// Refuses any endpoint that is not `https://` or `wss://`. In an enclave every
/// connection may be carried by the host, which reads and changes whatever is not under
/// TLS opened from inside. Each entry is `(what, url)`; the error names `what` and never
/// the URL, which can carry an API key.
pub fn require_tls(urls: &[(String, String)]) -> Result<()> {
    let plain: Vec<&str> = urls
        .iter()
        .filter(|(_, url)| {
            let scheme = url.split_once("://").map_or("", |(scheme, _)| scheme);
            !matches!(scheme.to_ascii_lowercase().as_str(), "https" | "wss")
        })
        .map(|(what, _)| what.as_str())
        .collect();
    ensure!(
        plain.is_empty(),
        "in an enclave every endpoint must be https:// or wss://, since the host may \
         carry the bytes and could read or change anything else; not so: {}",
        plain.join(", ")
    );
    Ok(())
}

async fn install(
    config_path: &Path,
    credentials: &Credentials,
    ciphertexts: BTreeMap<String, String>,
    config: String,
    release: &dyn SecretRelease,
) -> Result<(Vec<String>, [u8; seal::KEY_LEN])> {
    ensure!(
        !ciphertexts.is_empty(),
        "the boot message carries no secrets"
    );
    let names: Vec<String> = ciphertexts.keys().cloned().collect();
    let blobs = ciphertexts
        .into_iter()
        .map(|(name, text)| {
            base64::engine::general_purpose::STANDARD
                .decode(text.trim())
                .map(|blob| (name, blob))
                .map_err(|_| eyre!("a secret's ciphertext is not base64"))
        })
        .collect::<Result<Vec<_>>>()?;
    let plaintexts = release
        .release(credentials, &blobs)
        .await
        .wrap_err("releasing the secrets")?;
    ensure!(
        plaintexts.len() == names.len(),
        "the release answered {} secrets for {} ciphertexts",
        plaintexts.len(),
        names.len()
    );
    let mut secrets = BTreeMap::new();
    for (name, plaintext) in names.iter().zip(plaintexts) {
        let text = String::from_utf8(plaintext)
            .map_err(|_| eyre!("secret {name} does not decrypt to text"))?;
        secrets.insert(name.clone(), text.trim_end_matches(['\n', '\r']).to_owned());
    }
    // The secrets stand in for the environment here, so a variable an earlier release read
    // is refused among them as it is there (see `pusher::run_inner`).
    crate::cli::refuse_removed_vars(|name| secrets.get(name).map(std::ffi::OsString::from))?;
    let seal_key = seal::parse_key(secrets.get(SEAL_KEY_SECRET).ok_or_else(|| {
        eyre!("no {SEAL_KEY_SECRET} among the secrets; the config cannot be opened")
    })?)
    .wrap_err(SEAL_KEY_SECRET)?;
    let sealed = base64::engine::general_purpose::STANDARD
        .decode(config.trim())
        .map_err(|_| eyre!("the sealed config is not base64"))?;
    let opened = seal::open(&seal_key, &sealed)?;
    write_private(config_path, &opened)?;
    crate::secrets::install(secrets)?;
    Ok((names, seal_key))
}

/// Writes `bytes` to `path`, readable by this process only.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .wrap_err_with(|| format!("opening {}", path.display()))?;
    file.write_all(bytes)
        .wrap_err_with(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::protocol::read_frame;

    use super::*;

    const FILE: &str = r#"
[link]
kind = "vsock"
port = 5000

[[link.forward]]
listen = "127.0.0.1:443"
cid = 3
port = 8001

[[link.accept]]
port = 9464
to = "127.0.0.1:9464"

[release]
kind = "aws-nitro-kms"
region = "eu-west-1"
key_id = "arn:aws:kms:eu-west-1:111122223333:key/1234abcd-12ab-34cd-56ef-1234567890ab"
endpoint = "https://127.0.0.1:8443"

[backoffice]
key_secret = "BACKOFFICE_TLS_KEY"
hosts = ["quotes.example.com"]
google = { client_id = "id.apps.googleusercontent.com", allowed_domains = ["example.com"] }
"#;

    /// The shipped example is a file the parser takes, so the docs that point at it do not
    /// point at something stale.
    #[test]
    fn the_example_enclave_file_parses() {
        let example = include_str!("../../../deploy/aws-nitro/enclave.example.toml");
        let settings = Settings::parse(example).unwrap();
        assert!(settings.backoffice.is_some());
    }

    #[test]
    fn only_tls_endpoints_pass_and_the_refusal_does_not_print_the_url() {
        let ok = vec![
            (
                "rpc_url".to_owned(),
                "https://node.example/key123".to_owned(),
            ),
            (
                "builder a".to_owned(),
                "WSS://builder.example/ws".to_owned(),
            ),
        ];
        require_tls(&ok).unwrap();
        let bad = vec![
            (
                "rpc_url".to_owned(),
                "http://node.example/key123".to_owned(),
            ),
            ("endpoints.binance".to_owned(), "ws://mock".to_owned()),
            ("rpc_ws_url".to_owned(), "wss://fine".to_owned()),
        ];
        let err = require_tls(&bad).unwrap_err().to_string();
        assert!(
            err.contains("rpc_url") && err.contains("endpoints.binance"),
            "{err}"
        );
        assert!(!err.contains("rpc_ws_url"), "{err}");
        assert!(!err.contains("key123"), "{err}");
    }

    #[test]
    fn the_file_names_its_link_and_release_by_kind_and_its_mistakes_are_named() {
        let settings = Settings::parse(FILE).unwrap();
        let LinkKind::Vsock {
            port,
            forward,
            accept,
        } = &settings.link
        else {
            panic!("a vsock link");
        };
        assert_eq!((*port, forward[0].port, accept[0].port), (5000, 8001, 9464));
        let ReleaseKind::AwsNitroKms { region, .. } = &settings.release else {
            panic!("an aws-nitro-kms release");
        };
        assert_eq!(region, "eu-west-1");
        let backoffice = settings.backoffice.unwrap();
        assert_eq!(backoffice.allowed_domains, ["example.com"]);
        assert_eq!(backoffice.hosts().unwrap(), ["quotes.example.com"]);

        let cases = [
            (
                FILE.replace("kind = \"vsock\"", "kind = \"carrier-pigeon\""),
                "unknown variant",
            ),
            (
                FILE.replace("kind = \"aws-nitro-kms\"", "kind = \"other\""),
                "unknown variant",
            ),
            (FILE.replace("port = 5000\n", ""), "port"),
            (FILE.replace("region = \"eu-west-1\"\n", ""), "region"),
            (
                FILE.replace("arn:aws:kms:eu-west-1:111122223333:key/", "alias/"),
                "ARN",
            ),
            (
                FILE.replace("https://127.0.0.1:8443", "http://127.0.0.1:8443"),
                "endpoint must be https",
            ),
            (
                FILE.replace(", allowed_domains = [\"example.com\"]", ""),
                "no one is allowed in",
            ),
            (
                FILE.replace("id.apps.googleusercontent.com", "id.example.com"),
                "not a Google OAuth client ID",
            ),
            (
                FILE.replace("hosts = [\"quotes.example.com\"]\n", ""),
                "missing field `hosts`",
            ),
            (
                FILE.replace("[\"quotes.example.com\"]", "[]"),
                "hosts is empty",
            ),
            (
                FILE.replace(
                    "[\"quotes.example.com\"]",
                    "[\"https://quotes.example.com\"]",
                ),
                "not a hostname",
            ),
            // #36's first [backoffice] had the server side of an OAuth login; the sign-in
            // now checks Google's ID tokens, and a file still written for the old one says so.
            (
                FILE.replace(
                    "allowed_domains",
                    "client_secret_secret = \"S\", allowed_domains",
                ),
                "unknown field `client_secret_secret`",
            ),
            (
                FILE.replace("cid = 3", "cid = 3\nextra = 1"),
                "unknown field",
            ),
        ];
        for (text, expected) in cases {
            let err = format!("{:#}", Settings::parse(&text).unwrap_err());
            assert!(err.contains(expected), "{expected:?} not in {err}");
        }
    }

    /// A release that answers each ciphertext with the same bytes: what a test's host sends
    /// is already the plaintext, and the boot's own steps are what is under test.
    pub(super) struct PlainRelease;

    /// A link no boot helper ever connects to: `kind = "silent"`, for a run held in its boot.
    pub(super) struct SilentLink;

    impl HostLink for SilentLink {
        fn accept(&self) -> BoxFuture<'_, Result<Stream>> {
            Box::pin(std::future::pending())
        }
    }

    impl SecretRelease for PlainRelease {
        fn release<'a>(
            &'a self,
            _credentials: &'a Credentials,
            secrets: &'a [(String, Vec<u8>)],
        ) -> BoxFuture<'a, Result<Vec<Vec<u8>>>> {
            Box::pin(async move { Ok(secrets.iter().map(|(_, blob)| blob.clone()).collect()) })
        }
    }

    /// A release that records what it was asked to open and opens nothing: the boot's side of
    /// the binding is that each ciphertext reaches the release under the name the host sent
    /// it with, for KMS to hold it to (the name is the encryption context).
    struct RecordingRelease(std::sync::Mutex<Vec<(String, Vec<u8>)>>);

    impl SecretRelease for RecordingRelease {
        fn release<'a>(
            &'a self,
            _credentials: &'a Credentials,
            secrets: &'a [(String, Vec<u8>)],
        ) -> BoxFuture<'a, Result<Vec<Vec<u8>>>> {
            self.0.lock().unwrap().extend_from_slice(secrets);
            Box::pin(async move { Err(eyre!("InvalidCiphertextException")) })
        }
    }

    #[tokio::test]
    async fn each_ciphertext_reaches_the_release_under_its_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let release = RecordingRelease(Default::default());
        let secrets: BTreeMap<String, String> = [
            ("UPDATER_KEY_B".to_owned(), b64(b"ct-b")),
            (SEAL_KEY_SECRET.to_owned(), b64(b"ct-seal")),
            ("UPDATER_KEY_A".to_owned(), b64(b"ct-a")),
        ]
        .into();
        let err = install(
            &config_path,
            &Credentials::default(),
            secrets,
            b64(b"sealed"),
            &release,
        )
        .await
        .unwrap_err();
        // A refusal from the key service is a refused boot, with nothing written.
        assert!(format!("{err:#}").contains("InvalidCiphertext"), "{err:#}");
        assert!(!config_path.exists());
        assert_eq!(
            *release.0.lock().unwrap(),
            [
                (SEAL_KEY_SECRET.to_owned(), b"ct-seal".to_vec()),
                ("UPDATER_KEY_A".to_owned(), b"ct-a".to_vec()),
                ("UPDATER_KEY_B".to_owned(), b"ct-b".to_vec()),
            ]
        );
    }

    /// The host's certificate and the released key are served as `tls.rs` serves any pair:
    /// written where only this process reads them, and refused when they do not match.
    #[test]
    fn the_backoffice_certificate_is_written_privately_and_must_match_its_key() {
        let read = |name: &str| std::fs::read_to_string(crate::tls::tests::fixture(name)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        load_tls(&read("a.crt"), &read("a.key"), dir.path()).unwrap();
        #[cfg(unix)]
        for name in ["backoffice.crt", "backoffice.key"] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
        let err = format!(
            "{:#}",
            load_tls(&read("a.crt"), &read("b.key"), dir.path())
                .err()
                .unwrap()
        );
        assert!(
            err.contains("not a certificate and its private key"),
            "{err}"
        );

        let settings = Settings::parse(FILE).unwrap().backoffice.unwrap();
        let err = format!("{:#}", settings.tls(None, dir.path()).err().unwrap());
        assert!(err.contains("handed in no certificate"), "{err}");
        let err = format!(
            "{:#}",
            settings
                .tls(Some(&read("a.crt")), dir.path())
                .err()
                .unwrap()
        );
        assert!(
            err.contains("BACKOFFICE_TLS_KEY is not among the secrets"),
            "{err}"
        );
    }

    #[test]
    fn a_url_crossing_to_the_host_keeps_its_scheme_and_host_only() {
        let line = "Error: failed to connect to RPC: reqwest error: error sending request for \
                    url (https://eth-mainnet.g.alchemy.com/v2/k3yk3yk3y?x=1): connection closed";
        let scrubbed = scrub_urls(line);
        assert_eq!(
            scrubbed,
            "Error: failed to connect to RPC: reqwest error: error sending request for url \
             (https://eth-mainnet.g.alchemy.com): connection closed"
        );
        assert_eq!(
            scrub_urls("wss://user:pw@node.example:8546/ws, then postgres://u:p@db:5432/feed."),
            "wss://node.example:8546, then postgres://db:5432."
        );
        // Text with no URL, a bare `://`, and a non-ASCII character before a scheme.
        assert_eq!(scrub_urls("halted WETH/USDC"), "halted WETH/USDC");
        assert_eq!(scrub_urls("a :// b"), "a :// b");
        assert_eq!(scrub_urls("é https://h/k"), "é https://h");
        // A quote inside the path is part of it; one closing the sentence is kept.
        assert_eq!(scrub_urls("at https://h/v2/ab'cd now"), "at https://h now");
        assert_eq!(scrub_urls("url 'https://h/v2/key'."), "url 'https://h'.");
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[tokio::test]
    async fn a_boot_installs_the_secrets_opens_the_config_and_keeps_the_channel() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let seal_key_hex = "0303030303030303030303030303030303030303030303030303030303030303";
        let seal_key = seal::parse_key(seal_key_hex).unwrap();
        let sealed = seal::seal(&seal_key, b"[settings]\nrequote_ms = 40\n").unwrap();

        let (host_end, run_end) = tokio::io::duplex(1 << 16);
        let (mut host_reader, mut host_writer) = tokio::io::split(host_end);
        write_frame(
            &mut host_writer,
            &HostMessage::Boot {
                credentials: Credentials::default(),
                secrets: [
                    (SEAL_KEY_SECRET.to_owned(), b64(seal_key_hex.as_bytes())),
                    ("QU_ENCLAVE_TEST_KEY".to_owned(), b64(b"0xabc\n")),
                ]
                .into(),
                config: b64(&sealed),
                backoffice_certificate: Some("-----BEGIN CERTIFICATE-----".into()),
            },
        )
        .await
        .unwrap();

        let booted = boot_on(&config_path, run_end, &PlainRelease).await.unwrap();
        assert_eq!(booted.secrets.len(), 2);
        assert_eq!(
            booted.backoffice_certificate.as_deref(),
            Some("-----BEGIN CERTIFICATE-----")
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "[settings]\nrequote_ms = 40\n"
        );
        assert_eq!(
            crate::secrets::lookup("QU_ENCLAVE_TEST_KEY").as_deref(),
            Some("0xabc")
        );
        let ready = next_frame(&mut host_reader).await;
        assert_eq!(
            ready,
            RunMessage::Ready {
                secrets: vec![SEAL_KEY_SECRET.to_owned(), "QU_ENCLAVE_TEST_KEY".to_owned()]
            }
        );

        // The channel carries log lines out, URLs cut to their host, and a saved config back,
        // sealed under the key. `HOST` directly: `host()` answers only in a process that
        // booted for real, which a test process never is.
        let host = HOST.get().expect("the boot kept the channel");
        host.log("stdout", "hello from https://node.example/v2/key");
        let frame = next_frame(&mut host_reader).await;
        assert_eq!(
            frame,
            RunMessage::Log {
                stream: "stdout".into(),
                line: "hello from https://node.example".into(),
            }
        );
        std::fs::write(&config_path, "[settings]\nrequote_ms = 30\n").unwrap();
        assert!(host.config_written(&config_path));
        let frame = next_frame(&mut host_reader).await;
        let RunMessage::Config { sealed } = frame else {
            panic!("expected the sealed config, got {frame:?}");
        };
        let blob = base64::engine::general_purpose::STANDARD
            .decode(sealed)
            .unwrap();
        assert_eq!(
            seal::open(&seal_key, &blob).unwrap(),
            b"[settings]\nrequote_ms = 30\n"
        );

        // A frame this build cannot read is skipped, and the next ones still arrive: a reload
        // and a shutdown, each to the value the run waits on (not `reload_requested` and
        // `shutdown_requested`, which only listen in a process that booted for real).
        let mut stop = SHUTDOWN.subscribe();
        let unknown = br#"{"kind":"rotate_keys"}"#;
        host_writer
            .write_all(&(unknown.len() as u32).to_be_bytes())
            .await
            .unwrap();
        host_writer.write_all(unknown).await.unwrap();
        write_frame(&mut host_writer, &HostMessage::Reload)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), RELOAD.notified())
            .await
            .expect("the reload after an unreadable frame was delivered");
        write_frame(&mut host_writer, &HostMessage::Shutdown)
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stop.wait_for(|stop| *stop),
        )
        .await
        .expect("the shutdown was delivered")
        .unwrap();

        // Once the host closes its end, a save is still written but says it was not kept.
        drop((host_reader, host_writer));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while host.config_written(&config_path) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the reader noticed the host closed the link");
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "[settings]\nrequote_ms = 30\n"
        );
    }

    /// A channel to a host at the other end of an in-memory link, without the process-wide
    /// [`HOST`], which only one test can set: the host's reading end, and the run's reading
    /// end, kept so the link stays open.
    fn channel(
        seal_key: [u8; seal::KEY_LEN],
    ) -> (
        Host,
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
    ) {
        let (host_end, run_end) = tokio::io::duplex(1 << 16);
        let (host_reader, _host_writer) = tokio::io::split(host_end);
        let (run_reader, run_writer) = tokio::io::split(run_end);
        // The host's writing half is dropped: only the reading end matters to the writer.
        (Host::start(run_writer, seal_key), host_reader, run_reader)
    }

    /// A frame over the protocol's bound is refused before a byte of it is written, so it
    /// is the run's mistake and not the link's: dropped, said to the host, and every frame
    /// after it still arrives. A log line quoting a venue's whole answer was once enough to
    /// take the link down for the rest of the run.
    #[tokio::test]
    async fn a_frame_over_the_bound_is_dropped_and_the_link_stays_up() {
        let key = [5u8; seal::KEY_LEN];
        let (host, mut host_reader, _run_reader) = channel(key);
        // Past `log`, which cuts a line long before this.
        let _ = host.out.send(Outgoing::Frame(RunMessage::Log {
            stream: "stderr".into(),
            line: "x".repeat(protocol::MAX_FRAME),
        }));
        let RunMessage::Log { line, .. } = next_frame(&mut host_reader).await else {
            panic!("expected the note on the dropped frame");
        };
        assert!(line.contains("a log frame was not sent"), "{line}");
        assert!(host.up.load(Ordering::SeqCst), "the link stays up");
        host.log("stdout", "after");
        assert_eq!(
            next_frame(&mut host_reader).await,
            RunMessage::Log {
                stream: "stdout".into(),
                line: "after".into(),
            }
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[settings]\n").unwrap();
        assert!(host.config_written(&path));
        assert!(matches!(
            next_frame(&mut host_reader).await,
            RunMessage::Config { .. }
        ));
    }

    /// A log line is cut to [`MAX_LOG_LINE`] bytes, on a character boundary, saying how
    /// much went; a short one is left as it is.
    #[tokio::test]
    async fn a_long_log_line_is_cut_before_it_reaches_the_host() {
        let (host, mut host_reader, _run_reader) = channel([6u8; seal::KEY_LEN]);
        // Nine megabytes, with a two-byte character across the cut.
        let long = format!("{}é{}", "a".repeat(MAX_LOG_LINE - 1), "b".repeat(9 << 20));
        host.log("stderr", &long);
        let RunMessage::Log { line, .. } = next_frame(&mut host_reader).await else {
            panic!("expected the cut line");
        };
        let kept = MAX_LOG_LINE - 1;
        assert_eq!(&line[..kept], &long[..kept]);
        assert!(
            line.ends_with(&format!("… ({} bytes cut)", long.len() - kept)),
            "{}",
            &line[kept..]
        );
        assert!(host.up.load(Ordering::SeqCst));
        assert_eq!(cap_line("short".into()), "short");
    }

    /// A config too large for a frame is answered as not persisted, rather than as queued
    /// and then dropped by the writer, and leaves the link up for the next one.
    #[tokio::test]
    async fn a_config_too_large_to_send_is_not_persisted() {
        let (host, mut host_reader, _run_reader) = channel([7u8; seal::KEY_LEN]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Base64 makes four bytes of three: this seals to a frame over the bound.
        std::fs::write(&path, "#".repeat(protocol::MAX_FRAME / 4 * 3 + 1)).unwrap();
        assert!(!host.config_written(&path));
        assert!(host.up.load(Ordering::SeqCst), "the link stays up");
        std::fs::write(&path, "[settings]\n").unwrap();
        assert!(host.config_written(&path));
        assert!(matches!(
            next_frame(&mut host_reader).await,
            RunMessage::Config { .. }
        ));
    }

    /// The next frame the run sent the host, or a failure rather than a hang: the writer
    /// task keeps the run's end open for as long as the test process lives.
    async fn next_frame<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> RunMessage {
        tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(reader))
            .await
            .expect("the run sent the frame")
            .unwrap()
            .expect("the run's end is still open")
    }

    /// A boot the run cannot take is answered `failed`, saying why, and writes nothing: no
    /// sealing key among the secrets; a config that does not open under the key it was
    /// handed (changed, or never sealed); a boot message this build cannot parse (a field it
    /// does not know, from a newer helper), which would otherwise end the run with nothing
    /// but a closed link for the host to go on; and a secret this release no longer reads.
    #[tokio::test]
    async fn a_boot_the_run_cannot_take_fails_says_why_and_writes_nothing() {
        let seal_key_hex = "0404040404040404040404040404040404040404040404040404040404040404";
        let mut tampered = seal::seal(
            &seal::parse_key(seal_key_hex).unwrap(),
            b"[settings]\nrequote_ms = 40\n",
        )
        .unwrap();
        let sealed = tampered.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        let boot = |secrets: &[(&str, &[u8])], config: &[u8]| {
            serde_json::to_vec(&HostMessage::Boot {
                credentials: Credentials::default(),
                secrets: secrets
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), b64(value)))
                    .collect(),
                config: b64(config),
                backoffice_certificate: None,
            })
            .unwrap()
        };
        let mut unknown_field: serde_json::Value =
            serde_json::from_slice(&boot(&[("OTHER", b"x")], b"x")).unwrap();
        unknown_field["nonce"] = "from a newer helper".into();

        let cases = [
            (boot(&[("OTHER", b"x")], b"not sealed"), SEAL_KEY_SECRET),
            (
                boot(&[(SEAL_KEY_SECRET, seal_key_hex.as_bytes())], &tampered),
                "does not open",
            ),
            (
                boot(&[(SEAL_KEY_SECRET, seal_key_hex.as_bytes())], b"not sealed"),
                "too short to be one",
            ),
            (
                serde_json::to_vec(&unknown_field).unwrap(),
                "unknown field `nonce`",
            ),
            // A variable an earlier release read, handed over as a secret: refused as it is
            // when left in the environment.
            (
                boot(
                    &[
                        (SEAL_KEY_SECRET, seal_key_hex.as_bytes()),
                        ("REGISTRY", b"0xda7a"),
                    ],
                    &sealed,
                ),
                "REGISTRY is still set",
            ),
            (
                boot(
                    &[
                        (SEAL_KEY_SECRET, seal_key_hex.as_bytes()),
                        ("TITAN_API_KEY", b"key"),
                    ],
                    &sealed,
                ),
                "TITAN_API_KEY",
            ),
        ];
        for (body, why) in cases {
            let dir = tempfile::tempdir().unwrap();
            let config_path = dir.path().join("config.toml");
            let (host_end, run_end) = tokio::io::duplex(1 << 16);
            let (mut host_reader, mut host_writer) = tokio::io::split(host_end);
            host_writer
                .write_all(&(body.len() as u32).to_be_bytes())
                .await
                .unwrap();
            host_writer.write_all(&body).await.unwrap();

            let err = boot_on(&config_path, run_end, &PlainRelease)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(why), "{why:?} not in {err:#}");
            let failed = next_frame(&mut host_reader).await;
            assert!(
                matches!(&failed, RunMessage::Failed { message } if message.contains(why)),
                "{why:?}: {failed:?}"
            );
            assert!(!config_path.exists(), "{why:?}: nothing was written");
        }
    }
}

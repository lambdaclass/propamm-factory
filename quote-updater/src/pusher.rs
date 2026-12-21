//! Startup: read the config file into the shared config (`state.rs`), build the client and
//! the metrics, run preflight, then either the builder-mode `Service` with its reload loop
//! or the node-mode ticker. This is the composition root today and becomes the `Pusher`
//! builder when the extension API lands.

use std::{sync::Arc, time::Duration};

use ethrex_rpc::clients::eth::EthClient;
use eyre::{Result, WrapErr, ensure, eyre};
use url::Url;

use crate::{
    RUNWAY_CHECK_BLOCKS, backoffice,
    cli::{
        Args, Mode, apply_file_settings, refuse_backoffice_flags_in_enclave,
        refuse_backoffice_in_node_mode, refuse_breakers_in_node_mode,
        refuse_open_backoffice_in_enclave, refuse_removed_vars, should_serve_metrics,
        validate_mode,
    },
    config, exporter, head, metrics,
    node::push_update,
    pair::{Live, SendOpts, all_or_none, build_live, collect_prices, colliding_label},
    preflight, record,
    service::{Service, finish_recording, record_config},
    state::SharedConfig,
    supervisor,
    tasks::Tasks,
    updater::{Outcome, Parts},
    vault, venue, volatile,
    watchdog::{DOWN_CHECK_INTERVAL, Watchdog, halt_notice, watchdog_verdict},
};

/// The supervisor restarts one pair's quote loop when it panics, which only works if the
/// panic unwinds: built with `panic = "abort"`, one pair's bug would end every pair's
/// quoting. Profiles are the one build setting a library cannot choose for its users
/// (Cargo reads them from the final binary's workspace only), so the library checks what
/// it was compiled with, and refuses at startup, the way every misconfigured safety
/// feature here is refused rather than warned about.
fn refuse_panic_abort(aborts: bool) -> Result<()> {
    ensure!(
        !aborts,
        "this binary was built with panic = \"abort\", so a panic in one pair would end \
         every pair's quoting instead of restarting that pair; build it with the default \
         panic = \"unwind\" (see the release profile in this repository's Cargo.toml)"
    );
    Ok(())
}

/// SIGHUP used to re-read the config file. Nothing does now: the config is read once, at
/// start, and changed through the shared config (`state.rs`). The signal's default
/// disposition is still to terminate, though, so one sent out of habit, or by a unit that
/// still declares `ExecReload`, would end the pusher without withdrawing a single quote.
/// So it is held for the whole run and answered with a line saying where changes go.
fn ignore_hangup(tasks: &mut Tasks, config: &std::path::Path) {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(mut stream) => {
            let config = config.display().to_string();
            tasks.spawn(async move {
                while stream.recv().await.is_some() {
                    tracing::warn!(
                        "SIGHUP ignored: {config} is read once, at start; change the pairs and \
                         builders through the backoffice API, and reload with POST /api/reload"
                    );
                }
            });
        }
        Err(err) => tracing::warn!(
            "could not listen for SIGHUP ({err}); one sent to this process will terminate it \
             without withdrawing its quotes"
        ),
    }
}

/// How the halt notice tells an operator to re-arm a pair its breaker halted: the one
/// thing that brings it back without restarting the others, one pair at a time.
/// `backoffice` is its base URL, scheme included.
fn rearm_hint(backoffice: Option<&str>, handle: bool) -> String {
    match (backoffice, handle) {
        (Some(url), _) => format!("POST {url}/api/pairs/<key_env>/rearm"),
        (None, true) => "UpdaterHandle::rearm".to_owned(),
        (None, false) => "this run has no backoffice to re-arm through; set [settings] \
                          backoffice_addr, which takes a restart"
            .to_owned(),
    }
}

/// `--check`'s verdict: it passes only when the chain report, every pair's price preview
/// and the label check all do. Returned rather than exited on, so a caller can run a check
/// inside its own process.
pub(crate) fn check_outcome(report_ok: bool, prices_ok: bool, no_collision: bool) -> Outcome {
    if report_ok && prices_ok && no_collision {
        Outcome::Success
    } else {
        Outcome::CheckFailed
    }
}

/// Runs until shut down, `--once` completes or `--check` has reported, and honours a
/// shutdown asked for during startup too: preflight and every pair's first price come
/// before anything quotes, and the RPC client has no timeout, so an RPC that accepts and
/// never answers would otherwise hold `shutdown(); wait()` for ever. Startup is dropped
/// where it stands then, which is safe because nothing is quoting yet: there is no quote
/// to withdraw, and the run's own `Tasks` take what it had spawned. Once a pair may quote
/// the run's loop takes the shutdown instead, withdrawing every quote on the way out.
pub(crate) async fn run(args: Args, parts: Parts) -> Result<Outcome> {
    // Neither is a `[settings]` key, so the flags already say what the run will do.
    let batch = if args.flags.check {
        Some("--check")
    } else if args.flags.once {
        Some("--once")
    } else {
        None
    };
    let (stop, cancel) = supervisor::shutdown_channel();
    let mut asked = cancel.clone();
    let quoting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let outcome = tokio::select! {
        // The run first, so a step that finished in the same poll as the shutdown is seen
        // to have raised `quoting` before the arm below reads it.
        biased;
        outcome = run_inner(args, parts, (stop, cancel), Arc::clone(&quoting)) => outcome,
        () = async {
            asked.wait().await;
            if quoting.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
        } => match batch {
            // A batch run that never finished did not do what it was asked, and a script
            // waiting on it must not read a pass.
            Some(what) => Err(eyre!("shut down during startup, before {what} finished")),
            None => Ok(Outcome::Success),
        },
    };
    // Inside an enclave nothing reads the process's stderr: the error that ends the run, by
    // either arm, goes to the host before the process exits, or nobody sees it.
    if let Some(host) = crate::enclave::host() {
        if let Err(err) = &outcome {
            host.log("stderr", &format!("Error: {err:#}"));
        }
        host.flush().await;
    }
    outcome
}

/// [`run`], minus the startup race: `shutdown_channel` is the one the race watches, and
/// `quoting` is raised just before the first pair may quote, which ends it.
async fn run_inner(
    mut args: Args,
    parts: Parts,
    shutdown_channel: (tokio::sync::watch::Sender<bool>, supervisor::Shutdown),
    quoting: Arc<std::sync::atomic::AtomicBool>,
) -> Result<Outcome> {
    refuse_panic_abort(cfg!(panic = "abort"))?;
    // A kind registered twice, a guard under the breaker's name, or two observers under one
    // name, is the binary's mistake: refused before anything else, whatever the config says.
    parts.registration_errors()?;
    let Parts {
        shutdown,
        key_lookup,
        kinds,
        control,
        observers,
        // Consumed by `run_from_env` before the run; a run inside a binary's own runtime
        // has that binary's subscriber.
        log_targets: _,
    } = parts;
    let kinds = Arc::new(kinds);
    let key_lookup = key_lookup.unwrap_or_else(|| Arc::new(config::env_lookup));
    // Every long-lived task below is spawned through this, so none outlives `run`, on any
    // way out of it; see tasks.rs.
    let mut tasks = Tasks::default();
    // Refused before anything connects: a leftover key is a live credential, and the run
    // it would have authenticated must not start.
    refuse_removed_vars(|name| std::env::var_os(name))?;

    // One ctrl-c listener for the whole process, raised into a value every pair observes
    // whenever it next looks — including a pair between restarts, which has no future of
    // its own registered anywhere. See supervisor::Shutdown for what that fixes. Up here,
    // before the first step that waits on anything, the enclave's boot included (which
    // waits on the host's boot helper for as long as it takes to come): a shutdown asked for
    // during startup ends the run there (see `run`), so it has to be heard from the start.
    // The host's own request to stop is listened for from here too, and heard once the
    // boot has raised `enclave::active`.
    let (stop, mut cancel) = shutdown_channel;
    tasks.spawn(async move {
        // A binary's own trigger, if it set one, takes the same path as ctrl-c. So does the
        // host's request to stop, inside an enclave, whichever the binary chose, and still
        // when ctrl-c cannot be listened for.
        let trigger = async {
            match shutdown {
                Some(signal) => signal.await,
                None => {
                    if let Err(err) = tokio::signal::ctrl_c().await {
                        // Said out loud rather than left to be discovered by pressing
                        // ctrl-c: with no handler installed the default kill-on-SIGINT
                        // disposition still applies, so ctrl-c terminates the process
                        // abruptly instead of withdrawing each pair's live quote first.
                        tracing::warn!(
                            "could not listen for ctrl-c ({err}); a SIGINT will kill the \
                             process without cancelling live quotes"
                        );
                        std::future::pending::<()>().await;
                    }
                }
            }
        };
        tokio::select! {
            () = trigger => {}
            () = crate::enclave::shutdown_requested() => {}
        }
        tracing::info!("shutting down");
        stop.send_replace(true);
    });

    // Inside an enclave the config and every secret come from the host before anything
    // else: the config is opened onto `--config`, and the secrets become what every key,
    // pricer secret and venue key is looked up in. See enclave/.
    let enclave = match args.flags.enclave.clone() {
        Some(path) => {
            let settings = crate::enclave::Settings::load(&path)?;
            let booted = crate::enclave::boot(&settings, &args.flags.config).await?;
            tracing::info!(
                "enclave: booted with {} secret(s): {}",
                booted.secrets.len(),
                booted.secrets.join(", ")
            );
            Some((settings, booted))
        }
        None => None,
    };

    // The one time the config is read from the file. From here on the run's configuration is
    // the shared config built from it, which the backoffice API and an `UpdaterHandle`
    // change and the service converges onto; a change writes the file, keeping only its
    // `target` and `[settings]`, and never reads its pairs back (see state.rs). Before every
    // check below: each reads a setting the file may supply.
    let raw = config::load_raw(&args.flags.config)?;
    let file_settings = raw.settings.clone();
    let given = args.given.clone();
    apply_file_settings(&mut args, &|id| given.contains(id), &file_settings)?;

    // The reloads that wait for a verdict: the backoffice's, and an `UpdaterHandle`'s when
    // the run was `start`ed, which then supplies the channel so both share one. Bounded at
    // one in flight: the asker waits for its answer, so a second click is better made to
    // wait than buffered into a convergence nobody asked for. Read by every mode: a request
    // nobody answers would hang its sender.
    let (reloads, mut reload_requests, settled) = match control {
        Some(crate::updater::Control {
            reloads,
            requests,
            settled,
        }) => (reloads, requests, Some(settled)),
        None => {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            (tx, rx, None)
        }
    };
    // Where the service hears of a halt the kill switch made and the shared config recorded.
    // Unbounded: a halt never waits on the service.
    let (halts, mut halted) = tokio::sync::mpsc::unbounded_channel();
    let shared = Arc::new(SharedConfig::new(
        args.flags.config.clone(),
        raw,
        reloads,
        halts,
    ));
    // The handle's halt and resume are refused in node mode, which only now is known.
    if let Some(settled) = &settled {
        settled.send_replace(Some(crate::updater::Settled {
            mode: args.flags.mode,
            config: Arc::clone(&shared),
        }));
    }

    ensure!(
        args.flags.interval > 0,
        "interval must be at least 1 second"
    );
    // `--binance-ws` has a default, and the default must lose to `[settings.endpoints]`:
    // only a flag, a variable or the file's `binance_ws` (which `apply_file_settings` put
    // in `args` above) is a Binance endpoint somebody chose.
    let binance_ws = (args.given("binance_ws") || file_settings.binance_ws.is_some())
        .then_some(args.flags.binance_ws.as_str());
    let endpoints = venue::Endpoints::resolve(binance_ws, &file_settings.endpoints)?;
    validate_mode(
        args.flags.mode,
        args.flags.mine,
        args.flags.no_pin,
        args.flags.builders.is_some(),
    )?;
    // Where the backoffice is served, if anywhere: `--backoffice-ip` and `--backoffice-port`
    // over `[settings] backoffice_addr` (see `apply_file_settings`). Resolved once, and
    // refused here rather than at the bind, which comes after the RPC and preflight.
    let backoffice_addr = args.flags.backoffice_addr();
    refuse_backoffice_in_node_mode(args.flags.mode, backoffice_addr)?;
    let backoffice_addr = backoffice_addr.filter(|_| !args.flags.once);
    if let Some(addr) = backoffice_addr {
        backoffice::refuse_unspecified_bind(addr)?;
    }
    // Inside an enclave the host carries the backoffice's connections, so it is served only
    // with the HTTPS and sign-in the enclave file's [backoffice] sets up, and those, with
    // the names it answers to, come from there alone: the file is part of the image, which
    // the host cannot change. See `enclave::BackofficeSettings`.
    let enclave_backoffice = match &enclave {
        Some((settings, booted)) => {
            refuse_open_backoffice_in_enclave(backoffice_addr, settings.backoffice.is_some())?;
            if settings.backoffice.is_some() {
                refuse_backoffice_flags_in_enclave(&args.flags)?;
                if backoffice_addr.is_none() {
                    tracing::warn!(
                        "the enclave file has a [backoffice], but this run serves no \
                         backoffice; it is ignored"
                    );
                }
            }
            settings
                .backoffice
                .as_ref()
                .filter(|_| backoffice_addr.is_some())
                .map(|backoffice| (backoffice, booted.backoffice_certificate.as_deref()))
        }
        None => None,
    };
    let cors_origins = backoffice::parse_origins(&args.flags.backoffice_cors_origins)
        .wrap_err("--backoffice-cors-origin")?;
    if !cors_origins.is_empty() && backoffice_addr.is_none() {
        tracing::warn!(
            "--backoffice-cors-origin is set, but this run serves no backoffice for it to \
             answer for; it is ignored"
        );
    }
    let backoffice_hosts = match enclave_backoffice {
        Some((backoffice, _)) => backoffice.hosts()?,
        None => backoffice::parse_hosts(&args.flags.backoffice_hosts)
            .wrap_err("--backoffice-host or [settings] backoffice_hosts")?,
    };
    // The certificate is read here too, so a bad path or a key that is not the
    // certificate's is refused, by `--check` as well, before anything connects.
    let backoffice_tls = match enclave_backoffice {
        Some((backoffice, certificate)) => {
            // Beside the config: the one directory the run already writes to.
            let dir = args
                .flags
                .config
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            Some(backoffice.tls(certificate, dir)?)
        }
        None => match (args.flags.backoffice_tls()?, backoffice_addr) {
            (Some((cert, key)), Some(_)) => Some(crate::tls::Tls::load(cert, key)?),
            (Some(_), None) => {
                tracing::warn!(
                    "--backoffice-tls-cert is set, but this run serves no backoffice to serve \
                     it on; it is ignored"
                );
                None
            }
            (None, _) => None,
        },
    };
    // Checked here too, so a half setup (a client ID with no one allowed in, say) is refused,
    // by `--check` as well, before anything connects.
    let backoffice_google = match enclave_backoffice {
        Some((backoffice, _)) => Some(backoffice.google()?),
        None => match (
            crate::auth::GoogleSignIn::from_flags(
                args.flags.backoffice_google_client_id.as_deref(),
                &args.flags.backoffice_allow_domains,
                &args.flags.backoffice_allow_emails,
            )?,
            backoffice_addr,
        ) {
            (Some(google), Some(_)) => Some(google),
            (Some(_), None) => {
                tracing::warn!(
                    "--backoffice-google-client-id is set, but this run serves no backoffice \
                     to sign in to; it is ignored"
                );
                None
            }
            (None, _) => None,
        },
    };
    // Read here too, so a directory that is not a front end's build is refused, by `--check`
    // as well, before anything connects.
    let backoffice_ui = match (&args.flags.backoffice_ui, backoffice_addr) {
        (Some(dir), Some(_)) => Some(crate::backoffice_ui::Ui::load(dir)?),
        (Some(_), None) => {
            tracing::warn!(
                "--backoffice-ui is set, but this run serves no backoffice to serve it beside; \
                 it is ignored"
            );
            None
        }
        (None, _) => None,
    };
    // How the backoffice is reached, for every line that tells an operator where to go: by
    // the first name it answers to when it has one (over HTTPS, the one its certificate
    // names), by its address otherwise.
    let backoffice_scheme = if backoffice_tls.is_some() {
        "https"
    } else {
        "http"
    };
    let backoffice_url = backoffice_addr.map(|addr| match backoffice_hosts.first() {
        Some(name) => format!("{backoffice_scheme}://{name}:{}", addr.port()),
        None => format!("{backoffice_scheme}://{addr}"),
    });

    // Loaded before anything connects, though nothing here needs the chain: the file is
    // local, cheap and deterministic, while the RPC calls below are slow and can fail
    // transiently. Behind them this error would be unreachable by the only person it is
    // written for — whoever has no builders configured would first have to get an RPC up,
    // the PropAMM deployed and the updaters authorized to be told so.
    // With a backoffice an empty config is a fresh server about to be configured through
    // its API. Without one it is the mistake it has always been.
    let backoffice_bound = backoffice_addr.is_some();
    let config = config::config_from_raw(
        crate::config::RawConfig::clone(&shared.snapshot()),
        args.flags.price_decimals,
        backoffice_bound,
    )
    .wrap_err_with(|| format!("invalid config {}", args.flags.config.display()))?;
    // Every stanza names a registered kind and fits its config: checked with the file, before
    // anything connects.
    kinds.check(&config)?;
    // Taken before `config` is consumed below: halted pairs never become running pairs, but
    // their vaults are watched all the same.
    let vault_pairs_at_start = config.vault_pairs();

    // `--builders` replaces the config file's list rather than adding to it, so one list
    // is in force and a stale entry cannot survive in the other.
    let builders = match args.flags.mode {
        Mode::Builder => {
            let (source, list) = match args.flags.builders.as_deref() {
                Some(path) => {
                    let loaded = config::BuildersConfig::load(std::path::Path::new(path))
                        .wrap_err_with(|| format!("no usable builders config at {path}"))?;
                    (path.to_owned(), loaded.builders)
                }
                None => (
                    args.flags.config.display().to_string(),
                    config.builders.clone(),
                ),
            };
            // Same exception: the first thing anyone does on a fresh server is add a
            // builder, and they need the page up to do it.
            ensure!(
                !list.is_empty() || backoffice_bound,
                "no builders configured in {source}; builder mode has nothing to quote to \
                 without at least one [[builder]] entry (see config.example.toml), or pass \
                 --mode node to submit update transactions to --rpc-url instead"
            );
            Some((source, Arc::new(config::BuildersConfig { builders: list })))
        }
        Mode::Node => None,
    };

    refuse_breakers_in_node_mode(args.flags.mode, &config)?;
    let target = config.target;

    // Inside an enclave every connection is carried by the host, which reads and changes
    // whatever is not under TLS opened from in here. The backoffice, a reload and the Ondo
    // issuer's `api` hold to the same rule (see `enclave::active`).
    if enclave.is_some() {
        crate::enclave::require_tls(&crate::enclave::named_endpoints(
            &args.flags.rpc_url,
            args.flags.rpc_ws_url.as_deref(),
            binance_ws,
            &file_settings.endpoints,
            builders
                .as_ref()
                .map_or(&[][..], |(_, list)| &list.builders[..]),
        ))?;
    }

    // Built whether or not it is exported: the handles are threaded into every pair, so a run
    // with no listener records into a registry nobody scrapes rather than carrying an Option
    // down every call path.
    let metrics = Arc::new(metrics::Metrics::new()?);
    // Unconditional, and in both modes: which build is running and when it started are
    // process-wide facts, not something only builder mode's `Health` gates. See
    // `Metrics::register_process`'s doc comment for why this is split from
    // `register_health` below rather than being one call gated on builder mode.
    metrics.register_process(env!("CARGO_PKG_VERSION"))?;
    if let Some(addr) =
        should_serve_metrics(args.flags.metrics_addr, args.flags.check, args.flags.once)
    {
        // Fatal on failure, and deliberately before any pair starts quoting: see
        // exporter::bind.
        let (local, task) = exporter::bind(addr, Arc::clone(&metrics)).await?;
        tasks.adopt(&task);
        tracing::info!("metrics listening on http://{local}/metrics");
    }

    let url = Url::parse(&args.flags.rpc_url).wrap_err("invalid RPC url")?;
    if let Some(ws_url) = &args.flags.rpc_ws_url {
        // Checked before anything connects: a typo here would otherwise surface as a
        // redial loop in the logs, with polling quietly carrying the head.
        let scheme = Url::parse(ws_url)
            .wrap_err("invalid --rpc-ws-url")?
            .scheme()
            .to_owned();
        ensure!(
            scheme == "ws" || scheme == "wss",
            "--rpc-ws-url must be a ws:// or wss:// endpoint, got {scheme}://"
        );
    }
    let client = EthClient::new(url).wrap_err("failed to create RPC client")?;
    // Once per process, for both send paths: see SendOpts::chain_id. The first RPC call, so
    // also the one that says the endpoint is unreachable.
    let chain_id: u64 = client
        .get_chain_id()
        .await
        .wrap_err("failed to connect to RPC: could not read the chain id")?
        .try_into()
        .map_err(|_| eyre!("chain id does not fit a u64"))?;

    // Printed on every run, not just --check: the operator sees exactly which lanes, which
    // orientations and which keys are about to publish, before anything is sent.
    let target_kind = preflight::read_target_kind(&client, config.target).await;
    let report = preflight::build_report(
        &client,
        &config,
        |name: &str| key_lookup(name),
        &kinds,
        target_kind,
    )
    .await?;
    // The report ends in a newline and the output layer adds one per event.
    let rendered = report.render();
    tracing::info!("{}", rendered.strip_suffix('\n').unwrap_or(&rendered));
    // Before `--check` branches, so the one surface built to catch a config mistake reports
    // it as well as the run refusing it.
    let collision = colliding_label(&report.rows);
    if let Some((label, a, b)) = collision {
        tracing::warn!(
            "lanes {a:#x} and {b:#x} both resolve to the symbol label {label:?}; every metric \
             series for them would merge, including the breaker gauge one pair's trip would \
             then hide. Check the four token addresses: two lanes reporting the same symbols \
             usually means one of them is not the token it claims to be."
        );
    }
    if args.flags.check {
        // Feeds are connected only under --check. A normal run connects them a few lines
        // below on its way to quoting, and doing it twice would double every symbol's
        // startup wait for nothing.
        let prices = collect_prices(
            &config,
            &report,
            &endpoints,
            args.flags.price_decimals,
            &metrics,
            (&client, target),
            &kinds,
        )
        .await;
        let rendered = preflight::render_prices(&prices, args.flags.price_decimals);
        tracing::info!("{}", rendered.strip_suffix('\n').unwrap_or(&rendered));
        tracing::info!("\nnothing sent (--check)");
        return Ok(check_outcome(
            report.ok(),
            preflight::prices_ok(&prices),
            collision.is_none(),
        ));
    }
    ensure!(
        report.ok(),
        "preflight failed; fix the failures above (re-run with --check to re-inspect)"
    );
    ensure!(
        collision.is_none(),
        "two pairs share a metrics label; see the line above"
    );

    // Cloned before `resolve_pairs` consumes the config: these are what a reload diffs the
    // new file against, so the running pairs have to keep the stanzas they were built from.
    let specs = config.pairs.clone();
    let mut pairs = config::resolve_pairs(config, |name: &str| key_lookup(name))?;
    // Adopt preflight's on-chain symbol label (e.g. "USDC/USDT") for the rest of the run,
    // so push/quote logs read the same way the report above did. A pair whose symbols
    // preflight could not resolve simply keeps the "lane 0x…" fallback resolve_pairs
    // already gave it.
    for resolved in &mut pairs {
        if let Some(row) = report
            .rows
            .iter()
            .find(|row| row.lane == resolved.pair.lane)
        {
            resolved.pair.label = row.label.clone();
        }
    }
    // Every custom stanza against the pair it would price, before any lane is built: an
    // invalid one refuses the start, naming the pair and the kind.
    let shapes: Vec<_> = pairs
        .iter()
        .map(|pair| {
            (
                crate::pair::shape_of(pair, args.flags.price_decimals, target),
                &pair.pricing,
                pair.guards.as_slice(),
            )
        })
        .collect();
    kinds.validate(&shapes)?;
    // The feed recorder's handle, if recording is on: the feeds, the vault exporter and
    // every quote loop write into it from here on, and the writer that drains it into
    // Postgres is spawned below, once the shutdown signal it flushes on exists. A pusher
    // that is not a long-running service (--once) records nothing, like it serves no
    // metrics. The configuration this run starts from is its first row.
    // The database URL carries a password; inside an enclave it is one of the secrets the
    // host hands in rather than a variable of an environment there is none of.
    if args.flags.record_db_url.is_none() && crate::secrets::installed() {
        args.flags.record_db_url =
            crate::secrets::lookup("RECORD_DB_URL").filter(|url| !url.is_empty());
    }
    // The host carries the recorder's connection too, so inside an enclave it holds to the
    // TLS-only rule the endpoints did above: refused here, at startup, before anything runs.
    if enclave.is_some()
        && let Some(url) = &args.flags.record_db_url
    {
        record::require_tls(url)?;
    }
    let recorder = args
        .flags
        .record_db_url
        .as_ref()
        .filter(|_| !args.flags.once)
        .map(|_| record::Recorder::new());
    record_config(recorder.as_ref(), &shared.snapshot(), "startup");

    let opts = SendOpts {
        target,
        chain_id,
        no_pin: args.flags.no_pin,
        mine: args.flags.mine,
        once: args.flags.once,
        requote_ms: args.flags.requote_ms,
        disable_cross_region: args.flags.disable_cross_region,
        price_decimals: args.flags.price_decimals,
        recorder: recorder.clone(),
        quote_id: args.flags.quote_id,
    };

    // A feed that never delivers aborts the whole process rather than starting the pairs
    // that did work. The per-pair isolation argument is about failures *during* a run, where the
    // other pairs are already serving takers and killing them would turn one broken pair
    // into three; at startup nothing is serving anyone yet, so there is no working state to
    // protect, and quoting two of three lanes while the operator believes three are live is
    // exactly the quiet drop-out the design exists to prevent. `--check` fails on the same
    // condition, so the surprise lands at preflight rather than at 3am.
    //
    // Concurrently, so three pairs cost one FIRST_PRICE_TIMEOUT rather than three, and so a
    // second broken symbol is reported beside the first instead of behind its wait.
    // Every pair's vault balances, as one `quote_updater_vault_balance` series per (vault,
    // token). Spawned before `pairs` is consumed below; see `vault.rs` for why it is not
    // part of any pair.
    // Every reload replaces the set through `vault_pairs`, so a pair added after startup
    // is watched too.
    let (vault_pairs, vault_pairs_rx) = tokio::sync::watch::channel(vault_pairs_at_start);
    vault::spawn_vault_exporter(
        &mut tasks,
        client.clone(),
        target,
        vault_pairs_rx,
        Arc::clone(&metrics),
        recorder.clone(),
        // USD prices for the vault's tokens, from CoinGecko on the chain the tokens live on,
        // over the run's one HTTP client.
        match vault::UsdPricing::platform(chain_id) {
            Some(platform) => Some(vault::UsdPricing {
                http: endpoints.http(),
                // `[settings.endpoints] coingecko`, for a mock; CoinGecko's own API otherwise.
                endpoint: file_settings
                    .endpoints
                    .get("coingecko")
                    .cloned()
                    .unwrap_or_else(|| crate::venues::coingecko::DEFAULT_ENDPOINT.to_owned()),
                platform,
            }),
            None => {
                tracing::warn!("[vault] no CoinGecko prices for chain {chain_id}; no USD values");
                None
            }
        },
    );

    let endpoints_ref = &endpoints;
    let metrics_ref: &metrics::Metrics = &metrics;
    let histories = volatile::Histories::default();
    let histories_ref = &histories;
    let readers = vault::InventoryReaders::default();
    let readers_ref = &readers;
    let client_ref = &client;
    let recorder_ref = recorder.as_ref();
    let kinds_ref: &crate::kinds::Kinds = &kinds;
    let lives = all_or_none(
        futures_util::future::join_all(pairs.into_iter().map(|resolved| {
            let label = resolved.pair.label.clone();
            async move {
                (
                    label,
                    build_live(
                        resolved,
                        endpoints_ref,
                        args.flags.price_decimals,
                        metrics_ref,
                        (client_ref, target),
                        histories_ref,
                        readers_ref,
                        recorder_ref,
                        kinds_ref,
                    )
                    .await,
                )
            }
        }))
        .await,
    )?;

    // The recorder's writer: drains what the feeds and the exporter left into Postgres
    // once a second, and flushes one last time on shutdown. Failures stay inside it.
    // Adopted like every other task, so an error return below aborts it. The clean exits
    // drain it first through `finish_recording`, and the abort then finds it finished, or
    // stops one whose last flush outlasted that wait.
    let recording = match (&recorder, &args.flags.record_db_url) {
        (Some(recorder), Some(url)) => {
            tracing::info!("recording the feed and vault balances to postgres");
            let retention = args
                .flags
                .record_retention_days
                .map(|days| Duration::from_secs(u64::from(days) * 86_400));
            match retention {
                Some(_) => tracing::info!(
                    "recorded rows older than {} days are deleted",
                    args.flags.record_retention_days.unwrap_or_default()
                ),
                None => tracing::info!(
                    "no RECORD_RETENTION_DAYS: recorded rows are kept forever, and the \
                     database grows for as long as this runs"
                ),
            }
            let writer = record::spawn(url.clone(), recorder.clone(), cancel.clone(), retention);
            tasks.adopt(&writer);
            Some(writer)
        }
        _ => None,
    };

    // Above the mode branch, and held for the whole run. See `ignore_hangup`.
    ignore_hangup(&mut tasks, &args.flags.config);
    // Inside an enclave the host asks for a reload over the link (its `systemctl reload`):
    // like SIGHUP, there is nothing to re-read, so it is answered the same way.
    if enclave.is_some() {
        let config = args.flags.config.display().to_string();
        tasks.spawn(async move {
            loop {
                crate::enclave::reload_requested().await;
                tracing::warn!(
                    "reload asked for by the host, ignored: {config} is read once, at start; \
                     change the pairs and builders through the backoffice"
                );
            }
        });
    }

    // Builder mode: one supervised task per pair, each fanning its signed update out to
    // every configured builder (see quoting.rs).
    if let Some((builders_path, builders)) = builders {
        // Zero, not the pair count: `Service::spawn` counts each pair as it starts it, so
        // startup and a later reload go through the one path and cannot disagree.
        let health = Arc::new(supervisor::Health::new(0));
        // A fully halted pusher deliberately stays up rather than exiting (see the comment
        // below on `any_halted`), so it is otherwise a green, `Restart=on-failure` process
        // quoting nothing that no liveness probe would catch. These three gauges are what
        // make that state visible from the outside.
        metrics.register_health(Arc::clone(&health))?;

        // A pusher with a halted or dead pair is worse than a dead one you notice. What to
        // do about it depends on why: see `watchdog_verdict`.
        {
            let health = health.clone();
            // Named in the notice, so it says where to go and fix it. The configured
            // address, not the bound one, since the listener is opened further down.
            let backoffice_url = backoffice_url.clone();
            let rearm_hint = rearm_hint(backoffice_url.as_deref(), settled.is_some());
            tasks.spawn(async move {
                let mut last_notice: Option<tokio::time::Instant> = None;
                loop {
                    tokio::time::sleep(DOWN_CHECK_INTERVAL).await;
                    let now = tokio::time::Instant::now();
                    match watchdog_verdict(&health, last_notice, now) {
                        Watchdog::Quiet => {}
                        Watchdog::Notice => {
                            last_notice = Some(now);
                            tracing::warn!(
                                "{}",
                                halt_notice(
                                    health.census(),
                                    backoffice_url.as_deref(),
                                    &health.trips(),
                                    &rearm_hint
                                )
                            );
                        }
                    }
                }
            });
        }

        // One head watcher for every pair: the chain has one head, and polling it from
        // inside each pair's loop cost a round-trip per tick per pair (see head.rs).
        let head = head::spawn(
            &mut tasks,
            client.clone(),
            head::poll_interval(args.flags.requote_ms),
            head::POLL_TIMEOUT,
            args.flags.rpc_ws_url.clone(),
            // Registered here and not in `Metrics::new`, so the watcher's three series exist
            // only in the mode that has a watcher: see `register_head`.
            metrics.register_head()?,
        );

        // Told when a pair's task ends rather than joining a fixed set of handles: the set
        // is no longer fixed. A reload adds and removes lanes while the loop below runs, and
        // a halt ends one task while the others carry on.
        let (done, mut finished) = tokio::sync::mpsc::unbounded_channel();
        let pair_states = backoffice::PairStates::default();
        // The observers' tasks, owned by the run like every other. Started here and not
        // above the mode branch: every event is about a lane the service adopts or a
        // reload it answers, so this is the one mode with anything to tell them.
        let (observers, observer_tasks) = crate::observe::Observers::spawn(observers, &metrics);
        for handle in observer_tasks.handles() {
            tasks.adopt(handle);
        }
        let mut service = Service {
            target_kind,
            client: client.clone(),
            opts: opts.clone(),
            builders,
            builders_path,
            builders_from_config: args.flags.builders.is_none(),
            backoffice_bound,
            head,
            metrics: metrics.clone(),
            health: health.clone(),
            reload_metrics: metrics.register_reload()?,
            endpoints: endpoints.clone(),
            price_decimals: args.flags.price_decimals,
            histories,
            readers,
            recorder: recorder.clone(),
            global: cancel.clone(),
            running: std::collections::BTreeMap::new(),
            outstanding: 0,
            next_id: 0,
            vault_pairs,
            pair_states: pair_states.clone(),
            key_lookup: Arc::clone(&key_lookup),
            kinds: Arc::clone(&kinds),
            observers: observers.clone(),
            halt_flags: shared.halt_flags(),
            kept_trips: Default::default(),
            #[cfg(test)]
            on_stopping: None,
        };
        // From here a shutdown goes through the loop below, which withdraws every quote.
        quoting.store(true, std::sync::atomic::Ordering::SeqCst);
        for (built, spec) in lives.into_iter().zip(specs) {
            service.spawn(built, spec, done.clone());
        }

        // Not under `--once`: there is nothing to converge, and binding a port from a batch
        // run is a surprise.
        let _backoffice = match backoffice_addr {
            Some(addr) => {
                let scheme = backoffice_scheme;
                let mut answering = Vec::new();
                if !backoffice_hosts.is_empty() {
                    answering.push(format!("reached as {}", backoffice_hosts.join(", ")));
                }
                if !cors_origins.is_empty() {
                    answering.push(format!("CORS for {}", cors_origins.join(", ")));
                }
                if let Some(google) = &backoffice_google {
                    answering.push(google.describe());
                }
                if let Some(ui) = &backoffice_ui {
                    answering.push(ui.describe());
                }
                let (local, task) = backoffice::bind(
                    addr,
                    Arc::clone(&shared),
                    client.clone(),
                    pair_states.clone(),
                    Arc::clone(&kinds),
                    backoffice::Access {
                        hosts: backoffice_hosts,
                        origins: cors_origins,
                        tls: backoffice_tls,
                        google: backoffice_google,
                        ui: backoffice_ui,
                    },
                )
                .await?;
                match answering.as_slice() {
                    [] => tracing::info!("backoffice API listening on {scheme}://{local}/api/"),
                    parts => tracing::info!(
                        "backoffice API listening on {scheme}://{local}/api/ ({})",
                        parts.join("; ")
                    ),
                }
                tasks.adopt(&task);
                Some(task)
            }
            None => None,
        };

        loop {
            tokio::select! {
                // Ctrl-c reaches every lane through its own stop, so each withdraws at its
                // builders on the way out instead of leaving a quote standing.
                _ = cancel.wait() => {
                    service.stop_all();
                    break;
                }
                // A pair's task ended: it halted on its breaker, finished cleanly under
                // `--once`, or ended for a reason nothing else reports. A halted lane
                // deliberately stays in the registry — it is exactly what a reload has to
                // find in order to bring it back — and `reap` sorts out which this was.
                Some((lane, id)) = finished.recv() => {
                    service.outstanding = service.outstanding.saturating_sub(1);
                    service.reap(lane, id);
                    if args.flags.once && service.outstanding == 0 {
                        break;
                    }
                }
                // A halt the kill switch already made: its lanes went silent at their next
                // tick, and are shut down here, in the loop's own time.
                Some(halt) = halted.recv() => {
                    service.retire_halted(halt).await;
                }
                // The backoffice or the handle, through the shared config, which waits for
                // the verdict to keep or drop the change it carries.
                Some(request) = reload_requests.recv() => {
                    // A halt is recorded, and its notice sent, before any change made
                    // after it asks for this reload: read first, so a resume never finds
                    // the notice of the halt it lifts still waiting.
                    while let Ok(halt) = halted.try_recv() {
                        service.retire_halted(halt).await;
                    }
                    let outcome = if args.flags.once {
                        // `--once` is a batch invocation: the pairs publish once and the run
                        // ends, so there is nothing still running to converge.
                        Err(crate::service::ReloadFailure::Rejected(
                            "--once has no running pair set to reload".to_owned(),
                        ))
                    } else {
                        service
                            .reload_and_report(&done, &request.config, &request.rearm)
                            .await
                    };
                    let _ = request.reply.send(outcome);
                }
            }
        }

        // Every lane has been asked to stop; wait for the withdraws to actually go out.
        // Draining rather than aborting, for the reason `Service::stop` gives.
        service.drain().await;
        // Every lane has ended and said so. What the observers still hold (those
        // `LaneStopped`s, a last block and its landing) is delivered before the run
        // returns and aborts their tasks, bounded by `DELIVERY_GRACE`. Before the `--once`
        // verdict below: that error is the run's own, and the trip behind it is the one
        // event an observer most needs to have been told.
        observer_tasks.finish().await;

        // A pair that halted on its circuit breaker used to park the process here, because
        // returning would end it and *any* exit status invites the restart the halt exists to
        // prevent: zero reads as success to a shell loop or `Restart=always`, and non-zero is
        // precisely what `Restart=on-failure` acts on. The loop above is now what keeps the
        // process up — it exits only when the operator asks it to — and it does something the
        // park could not: the pair's re-arm brings the halted lane back without the restart
        // that would have cleared every other lane's breaker too.
        //
        // `--once` is unchanged. It is a batch invocation, not a service: a script or CI job
        // is waiting on it, and a trip means the run did not do what it was asked, so it fails
        // rather than parking or reporting success.
        ensure!(
            !(args.flags.once && health.any_halted()),
            "a pair halted on its circuit breaker, so --once did not publish every \
             pair; see the trip reported above"
        );
        finish_recording(recording).await;
        return Ok(Outcome::Success);
    }

    // Said once, before anything is pushed: a binary's observers are not started here,
    // and quiet ones would otherwise look like a broken observer. See observe.rs.
    if let Some(notice) = crate::observe::node_mode_notice(&observers) {
        tracing::warn!("{notice}");
    }
    drop(observers);

    // Node mode has no `Service`, no reload, and so only ever one generation of each pair:
    // every lane adopts its own series here, where the builder path's `Service::spawn` does
    // it. Without this the gauges `adopt_metrics` seeds would stay at the registered 0 that
    // its doc comment explains is unsafe, and the feed would report nothing at all.
    // As in builder mode: the pushes below are the run's to finish.
    quoting.store(true, std::sync::atomic::Ordering::SeqCst);
    let lives: Vec<Live> = lives
        .into_iter()
        .map(|built| {
            crate::pair::adopt(
                &built.live,
                &built.adopted,
                args.flags.price_decimals,
                &metrics,
            );
            built.live
        })
        .collect();

    // RPC path: pairs are pushed sequentially within a tick. Distinct keys mean nonces
    // cannot collide, but --mine (anvil-only) would interleave anvil_mine across
    // concurrent tasks, and latency does not matter on a test path.
    if args.flags.once {
        for live in &lives {
            push_update(&client, live, &opts, true).await?;
        }
        return Ok(Outcome::Success);
    }

    tracing::info!(
        "pushing updates for {} pair(s) every {}s; ctrl-c to stop",
        lives.len(),
        args.flags.interval
    );
    let mut ticker = tokio::time::interval(Duration::from_secs(args.flags.interval));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pushes = 0u64;
    // Lanes whose halt was announced: once, not every tick (see `node::push_update`).
    let mut halted_said = std::collections::BTreeSet::new();
    loop {
        tokio::select! {
            // A value, not a signal future: recreating this arm on every iteration cannot
            // miss a SIGINT that arrived while a push was in flight, which a fresh
            // ctrl_c() per select! would (tokio's installed handler has already replaced
            // the default kill-on-SIGINT disposition, so nothing else would notice).
            _ = cancel.wait() => {
                finish_recording(recording).await;
                return Ok(Outcome::Success);
            }
            // No halt reaches node mode (the handle refuses it there), and nothing would run
            // to retire; read so the channel never fills.
            Some(_) = halted.recv() => {}
            // The handle's reload, answered rather than left waiting: the backoffice is
            // refused in this mode, so only a `start`ed run can ask.
            Some(request) = reload_requests.recv() => {
                let _ = request.reply.send(Err(crate::service::ReloadFailure::Rejected(
                    "--mode node has no supervised pair set to reload; it runs the config \
                     it started with"
                        .to_owned(),
                )));
            }
            _ = ticker.tick() => {
                // 0 is a multiple of everything, so the first tick prices the runway, just
                // as `drive`'s `blocks_seen` starting at 0 makes a lane's first block check
                // it. All pairs share the tick, so one counter serves them all.
                let check_runway = pushes.is_multiple_of(RUNWAY_CHECK_BLOCKS);
                pushes += 1;
                for live in &lives {
                    // A tripped lane is halted here too, and there is no reload to re-arm
                    // it: said once, then skipped rather than refused on every tick.
                    if let Some(trip) = live.latch.tripped() {
                        if halted_said.insert(live.pair.lane) {
                            tracing::warn!(
                                "[{}] {}; halted: node mode has no reload, so this pair will \
                                 not push again until a restart",
                                live.pair.label,
                                trip.reason.alarm
                            );
                        }
                        continue;
                    }
                    // A failed push (RPC blip, stale feed, dropped tx) must not stop the
                    // other pairs or kill the service; the next tick samples fresh values.
                    if let Err(err) = push_update(&client, live, &opts, check_runway).await {
                        tracing::warn!(
                            "[{}] push from {:#x} failed (will retry next tick): {err:#}",
                            live.pair.label,
                            live.pair.signer.address(),
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ethrex_common::{Address, U256};

    use super::*;

    #[test]
    fn a_binary_that_aborts_on_panic_is_refused() {
        let err = refuse_panic_abort(true).expect_err("refused");
        assert!(format!("{err}").contains("panic = \"abort\""), "{err}");
        refuse_panic_abort(false).expect("unwinding is what the supervisor needs");
    }

    #[test]
    fn check_passes_only_when_the_report_the_prices_and_the_labels_all_do() {
        assert_eq!(check_outcome(true, true, true), Outcome::Success);
        assert_eq!(check_outcome(false, true, true), Outcome::CheckFailed);
        assert_eq!(check_outcome(true, false, true), Outcome::CheckFailed);
        assert_eq!(check_outcome(true, true, false), Outcome::CheckFailed);
    }

    const ANVIL_KEY_0: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    /// What every in-process run test starts from: a mock RPC serving one USDC/USDT pair
    /// with a vault, an acking mock builder, and a config file naming both. The pair is
    /// `fixed` and `unguarded`: these runs stream nothing, and a fixed price otherwise needs
    /// a market to compare its price with.
    struct Fixture {
        rpc: crate::rpc_mock::MockRpc,
        /// Shared, so a `shutdown_on` future can wait on it.
        builder: std::sync::Arc<crate::builder::mock::Mock>,
        dir: std::path::PathBuf,
        config: std::path::PathBuf,
        /// The pair's tokens, as a handle names it.
        tokens: (Address, Address),
    }

    impl Fixture {
        async fn spawn(tag: &str) -> Self {
            Self::spawn_with(tag, "").await
        }

        /// `spawn`, with `pair_tail` appended to the pair's stanza: a `[[pairs.guards]]`
        /// table, say.
        async fn spawn_with(tag: &str, pair_tail: &str) -> Self {
            let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                .parse()
                .unwrap();
            let usdt: Address = "0xdAC17F958D2ee523a2206206994597C13D831ec7"
                .parse()
                .unwrap();
            let rpc = crate::rpc_mock::MockRpc::spawn(100).await;
            rpc.set_symbol(usdc, "USDC");
            rpc.set_symbol(usdt, "USDT");
            rpc.set_vault(Address::repeat_byte(0xaa));
            rpc.set_balance(Address::repeat_byte(0xaa), U256::exp10(24));
            let builder = crate::builder::mock::spawn(crate::builder::mock::Behaviour::Ack).await;

            let dir = std::env::temp_dir().join(format!("qu-run-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let config = dir.join("config.toml");
            std::fs::write(
                &config,
                format!(
                    r#"target = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"

[settings]
rpc_url = "{rpc}"
# A port nothing listens on: no test here streams a market, and one that named a symbol by
# mistake must fail to dial rather than reach the real venue.
binance_ws = "ws://127.0.0.1:1/ws"

[[pairs]]
tokens  = ["{usdc:#x}", "{usdt:#x}"]
key_env = "QU_TEST_KEY"
pricing = {{ kind = "fixed", mid = "1.0001", delta = "0.0002", unguarded = true }}
{pair_tail}
[[builder]]
name = "mock"
endpoint = "{ws}"
api_key = "k"
"#,
                    rpc = rpc.url,
                    ws = builder.url,
                ),
            )
            .unwrap();
            Self {
                rpc,
                builder: std::sync::Arc::new(builder),
                dir,
                config,
                tokens: (usdc, usdt),
            }
        }

        /// Waits until the builder's latest frame is a withdraw (a cancel carries no tx):
        /// the lane stopped, whether halted, tripped or removed.
        async fn wait_for_withdraw(&self, timeout: std::time::Duration) -> bool {
            tokio::time::timeout(timeout, async {
                while !self
                    .builder
                    .received()
                    .last()
                    .is_some_and(|r| r.tx.is_empty())
                {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .is_ok()
        }

        /// The pair as the file has it now.
        fn raw_pair(&self) -> crate::config::RawPair {
            crate::config::load_raw(&self.config)
                .unwrap()
                .pairs
                .remove(0)
        }

        /// The command line for this fixture's config, the metrics port left to the OS,
        /// plus `extra`.
        fn args(&self, extra: &[&str]) -> crate::Args {
            self.args_at("127.0.0.1:0", extra)
        }

        /// [`Self::args`] with the exporter on `metrics_addr`, for a test that scrapes it.
        fn args_at(&self, metrics_addr: &str, extra: &[&str]) -> crate::Args {
            let mut argv = vec![
                "quote-updater",
                "--config",
                self.config.to_str().unwrap(),
                "--metrics-addr",
                metrics_addr,
            ];
            argv.extend_from_slice(extra);
            crate::Args::try_parse_from(argv).unwrap()
        }

        /// The builder every run test uses: the fixture's key and the shipped pricing kinds,
        /// nothing else registered.
        fn updater(&self) -> crate::UpdaterBuilder {
            shipped(crate::Updater::builder())
                .key_lookup(|name| (name == "QU_TEST_KEY").then(|| ANVIL_KEY_0.to_owned()))
        }
    }

    /// `builder` with the three pricing kinds this crate ships registered, as a binary does.
    fn shipped(builder: crate::UpdaterBuilder) -> crate::UpdaterBuilder {
        builder
            .pricer("fixed", crate::pricing::Fixed)
            .pricer("feed", crate::pricing::Feed)
            .pricer("volatile", crate::pricing::Volatile)
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    /// `run` inside a caller's runtime: it starts, quotes to the builder, stops when
    /// `shutdown_on` fires, and leaves no task of its own behind: the head watcher, the
    /// exporter, the watchdog, the shutdown listener and the pair's own tasks all went
    /// with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_leaves_no_task_behind_in_the_callers_runtime() {
        use std::time::Duration;
        let fx = Fixture::spawn("owns").await;

        let before = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();
        let builder = std::sync::Arc::clone(&fx.builder);
        let run = fx
            .updater()
            .shutdown_on(async move {
                // Stop once the builder has seen a quote: the run really started.
                builder.wait_for(1, Duration::from_secs(10)).await;
            })
            .run(fx.args(&[]));
        let outcome = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
        assert_eq!(outcome, Outcome::Success);
        // Aborted tasks finish on their next poll; give them a moment.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();
        assert!(
            after <= before,
            "run left {} task(s) running",
            after - before
        );
    }

    /// `run` failing after the recorder's writer started (here the backoffice cannot bind
    /// its port) takes the writer with it, as it takes every other task: a writer left
    /// behind would keep draining a recorder nobody feeds into a database, inside the
    /// caller's runtime, for as long as that runtime lives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_that_fails_after_recording_started_leaves_no_writer_behind() {
        use std::time::Duration;
        let fx = Fixture::spawn("record-owned").await;
        // Taken, so the backoffice's bind fails once the pairs and the writer are running.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let text = std::fs::read_to_string(&fx.config).unwrap();
        std::fs::write(
            &fx.config,
            text.replacen(
                "[settings]\n",
                &format!(
                    "[settings]\nbackoffice_addr = \"{}\"\n",
                    taken.local_addr().unwrap()
                ),
                1,
            ),
        )
        .unwrap();

        let before = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();
        let run = fx
            .updater()
            .run(fx.args(&["--record-db-url", "postgresql://u:p@127.0.0.1:1/db"]));
        let err = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("fails within 20s")
            .expect_err("the backoffice cannot bind");
        assert!(format!("{err:#}").contains("backoffice"), "{err:#}");
        // Aborted tasks finish on their next poll; give them a moment.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();
        assert!(
            after <= before,
            "run left {} task(s) running",
            after - before
        );
    }

    /// A shutdown asked for during startup ends the run there: nothing quotes yet, so there
    /// is nothing to withdraw, and waiting for startup to finish could mean waiting for
    /// ever, since the RPC client has no timeout. Here the RPC accepts every connection
    /// and never answers. Paused time, so the test's own bound costs nothing.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_during_startup_ends_the_run_where_it_is() {
        use std::time::Duration;
        let fx = Fixture::spawn("startup-stop").await;
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        });
        let text = std::fs::read_to_string(&fx.config).unwrap();
        std::fs::write(&fx.config, text.replace(&fx.rpc.url, &silent_url)).unwrap();

        let handle = fx.updater().start(fx.args(&[]));
        // Long enough for the run to be stuck on its first RPC call.
        tokio::time::sleep(Duration::from_secs(5)).await;
        handle.shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(60), handle.wait())
            .await
            .expect("a shutdown during startup is not held up by the RPC")
            .expect("a service asked to stop before it quoted stops cleanly");
        assert_eq!(outcome, Outcome::Success);
    }

    /// The same, inside an enclave whose boot helper never comes: the boot waits on the
    /// link with no bound of its own, and a shutdown asked for meanwhile ends the run there.
    /// The test link never connects (`kind = "silent"`), so this process never boots and
    /// never raises `enclave::active` for the tests beside it.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_during_the_enclave_boot_ends_the_run_where_it_is() {
        use std::time::Duration;
        let fx = Fixture::spawn("enclave-boot-stop").await;
        let enclave = fx.config.with_file_name("enclave.toml");
        std::fs::write(
            &enclave,
            "[link]\nkind = \"silent\"\n\n[release]\nkind = \"plain\"\n",
        )
        .unwrap();
        let handle = fx
            .updater()
            .start(fx.args(&["--enclave", enclave.to_str().unwrap()]));
        // Long enough for the run to be waiting on the link.
        tokio::time::sleep(Duration::from_secs(5)).await;
        handle.shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(60), handle.wait())
            .await
            .expect("a shutdown during the enclave's boot is not held up by the host")
            .expect("a run asked to stop before it booted stops cleanly");
        assert_eq!(outcome, Outcome::Success);
        assert!(!crate::enclave::active());
    }

    /// A batch run stopped before it finished did not do what it was asked: `--check`
    /// stopped during startup is an error, not a passed check a script would act on.
    #[tokio::test(start_paused = true)]
    async fn a_check_stopped_during_startup_is_not_a_pass() {
        use std::time::Duration;
        let fx = Fixture::spawn("startup-stop-check").await;
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        });
        let text = std::fs::read_to_string(&fx.config).unwrap();
        std::fs::write(&fx.config, text.replace(&fx.rpc.url, &silent_url)).unwrap();

        let handle = fx.updater().start(fx.args(&["--check"]));
        tokio::time::sleep(Duration::from_secs(5)).await;
        handle.shutdown();
        let err = tokio::time::timeout(Duration::from_secs(60), handle.wait())
            .await
            .expect("a shutdown during startup is not held up by the RPC")
            .expect_err("an unfinished check did not pass");
        assert!(format!("{err:#}").contains("--check"), "{err:#}");
    }

    /// `start` inside a caller's runtime: the handle's `reload()` is answered by the run
    /// itself (an unchanged file is "nothing to do"), `shutdown()` stops it the graceful
    /// way and asks nothing of a second call, and `wait()` hands back how it ended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handle_reloads_and_shuts_down_a_run_in_the_callers_runtime() {
        use std::time::Duration;
        let fx = Fixture::spawn("handle").await;

        let handle = fx.updater().start(fx.args(&[]));
        fx.builder.wait_for(1, Duration::from_secs(10)).await;

        let code_reads = fx.rpc.calls("eth_getCode").len();
        assert_eq!(code_reads, 1, "the boot reads the target's code once");
        let line = tokio::time::timeout(Duration::from_secs(10), handle.reload())
            .await
            .expect("the run answers a reload")
            .expect("an unchanged file is accepted");
        assert!(
            line.contains("matches what is running; nothing to do"),
            "{line}"
        );
        // The target is fixed at boot, and so is what its code said.
        assert_eq!(
            fx.rpc.calls("eth_getCode").len(),
            code_reads,
            "a reload read the target's code again"
        );

        handle.shutdown();
        handle.shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
        assert_eq!(outcome, Outcome::Success);
    }

    /// The target's code is read at startup, and only a contract runs: a codeless target, or
    /// one whose code could not be read, fails `--check` and stops the run before it quotes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_refuses_a_target_that_is_not_a_contract() {
        use std::time::Duration;
        let fx = Fixture::spawn("target-code").await;
        for unreadable in [false, true] {
            if unreadable {
                fx.rpc.set_failing("eth_getCode", true);
            } else {
                fx.rpc.set_code("0x");
            }
            let checked = tokio::time::timeout(
                Duration::from_secs(20),
                fx.updater().start(fx.args(&["--check"])).wait(),
            )
            .await
            .expect("--check ends")
            .expect("--check reports, it does not error");
            assert_eq!(checked, Outcome::CheckFailed, "unreadable: {unreadable}");

            let run = tokio::time::timeout(
                Duration::from_secs(20),
                fx.updater().start(fx.args(&[])).wait(),
            )
            .await
            .expect("refused, not left running");
            let err = format!("{:#}", run.expect_err("the run refuses it"));
            assert!(err.contains("preflight failed"), "{err}");
            assert_eq!(fx.builder.count(), 0, "nothing was quoted");
        }
    }

    /// The handle is shared, never consumed: a caller races `wait()` against a stop trigger
    /// of its own and still calls `shutdown()` from the other arm. The `wait` the select
    /// dropped took nothing with it, so the next one hands back how the run ended, and one
    /// after that answers at once that the run is over rather than waiting forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handle_races_its_wait_against_a_trigger_and_still_shuts_down() {
        use std::time::Duration;
        let fx = Fixture::spawn("handle-select").await;

        let handle = fx.updater().start(fx.args(&[]));
        let builder = std::sync::Arc::clone(&fx.builder);
        let trigger = async move {
            builder.wait_for(1, Duration::from_secs(10)).await;
        };
        let ended = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                ended = handle.wait() => ended,
                _ = trigger => {
                    handle.shutdown();
                    handle.wait().await
                }
            }
        })
        .await
        .expect("stops within 30s");
        assert_eq!(ended.expect("runs and stops cleanly"), Outcome::Success);

        let again = tokio::time::timeout(Duration::from_secs(1), handle.wait())
            .await
            .expect("a wait after the end answers at once");
        assert!(
            format!(
                "{:#}",
                again.expect_err("the outcome was already handed back")
            )
            .contains("already"),
        );
    }

    /// A run with no pair set to converge answers a reload with why, rather than leaving
    /// the caller waiting: `--check` here, which reports and returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_with_nothing_to_reload_says_so() {
        use std::time::Duration;
        let fx = Fixture::spawn("handle-check").await;

        let handle = fx.updater().start(fx.args(&["--check"]));
        let err = tokio::time::timeout(Duration::from_secs(10), handle.reload())
            .await
            .expect("the run answers a reload")
            .expect_err("--check has nothing to reload");
        assert!(err.contains("has stopped"), "{err}");
        let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("ends within 20s")
            .expect("checks cleanly");
        assert_eq!(outcome, Outcome::Success);
    }

    /// Node mode set by the file rather than the flag is node mode all the same: the handle
    /// refuses to halt in it before touching the file, rather than writing the halt and
    /// leaving the run to reject the reload it cannot perform.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handle_refuses_a_halt_in_node_mode_the_file_chose() {
        use std::time::Duration;
        let fx = Fixture::spawn("handle-node").await;
        let text = std::fs::read_to_string(&fx.config).unwrap();
        std::fs::write(
            &fx.config,
            text.replacen("[settings]\n", "[settings]\nmode = \"node\"\n", 1),
        )
        .unwrap();

        let handle = fx.updater().start(fx.args(&[]));
        let err = tokio::time::timeout(Duration::from_secs(10), handle.halt(fx.tokens, "desk"))
            .await
            .expect("answered")
            .expect_err("node mode has nothing to halt");
        assert!(err.contains("node mode has no service to halt"), "{err}");
        assert!(!fx.raw_pair().halted);

        handle.shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
        assert_eq!(outcome, Outcome::Success);
    }

    /// A quote guard that halts the lane while its flag is up: a kill switch built on the
    /// latch, which is exactly what §3.4 says not to do, and the test shows why.
    mod kill {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        use crate::{
            guard::{Candidate, Gate, QuoteGuard, TripReason},
            pricing::{BuildCtx, Diagnostics},
        };

        #[derive(Clone, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        pub(super) struct Cfg {}

        pub(super) struct Kill(pub(super) Arc<AtomicBool>);

        impl QuoteGuard for Kill {
            fn check(&mut self, _: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                if self.0.load(Ordering::SeqCst) {
                    Gate::Halt(TripReason::new("kill switch"))
                } else {
                    Gate::Allow
                }
            }
        }

        /// Registers the guard on `builder`, sharing `flag` with the caller.
        pub(super) fn register(
            builder: crate::UpdaterBuilder,
            flag: &Arc<AtomicBool>,
        ) -> crate::UpdaterBuilder {
            let flag = Arc::clone(flag);
            builder.quote_guard_fn("kill", move |_: Cfg, _: &mut BuildCtx| {
                Ok(Kill(Arc::clone(&flag)))
            })
        }
    }

    /// A quote guard whose build trips its own lane's latch, the way a component that
    /// finds something wrong while building would, and then fails if its stanza says
    /// `fail = true`: a trip in the build window, for a lane that starts or for one whose
    /// rebuild is refused.
    mod tripwire {
        use crate::{
            guard::{Candidate, Cause, Gate, QuoteGuard, TripReason},
            pricing::{BuildCtx, Diagnostics},
        };

        #[derive(Clone, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        pub(super) struct Cfg {
            #[serde(default)]
            fail: bool,
        }

        pub(super) struct Allow;

        impl QuoteGuard for Allow {
            fn check(&mut self, _: &Candidate<'_>, _: &mut Diagnostics) -> Gate {
                Gate::Allow
            }
        }

        pub(super) fn register(builder: crate::UpdaterBuilder) -> crate::UpdaterBuilder {
            builder.quote_guard_fn("tripwire", |cfg: Cfg, ctx: &mut BuildCtx| {
                ctx.latch().trip(
                    "tripwire",
                    Cause::External,
                    TripReason::new("tripped while building"),
                );
                eyre::ensure!(!cfg.fail, "broken after tripping its latch");
                Ok(Allow)
            })
        }
    }

    /// Waits until `seen` holds an event `wanted` matches.
    async fn wait_for_event(
        seen: &std::sync::Mutex<Vec<crate::observe::Event>>,
        wanted: impl Fn(&crate::observe::Event) -> bool,
    ) -> bool {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !seen.lock().unwrap().iter().any(&wanted) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A trip in the build window (a guard's build tripping its own lane, at startup) is
    /// told after the lane's `LaneStarted`, not before: an observer never hears of a trip
    /// on a lane it has not been told started.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trip_during_the_build_is_told_after_the_lane_started() {
        use crate::observe::{Event, Recorder};
        let fx =
            Fixture::spawn_with("trip-build", "\n[[pairs.guards]]\nkind = \"tripwire\"\n").await;
        let (recorder, seen) = Recorder::new();
        let handle = tripwire::register(fx.updater())
            .observer(recorder)
            .start(fx.args(&[]));
        assert!(
            wait_for_event(&seen, |event| matches!(event, Event::LaneStopped { .. })).await,
            "the tripped lane halts: {:?}",
            seen.lock().unwrap()
        );
        handle.shutdown();
        tokio::time::timeout(std::time::Duration::from_secs(20), handle.wait())
            .await
            .expect("stops")
            .expect("cleanly");

        let seen = seen.lock().unwrap().clone();
        let transitions: Vec<&str> = seen
            .iter()
            .filter_map(|event| match event {
                Event::LaneStarted { .. } => Some("started"),
                Event::Tripped { .. } => Some("tripped"),
                Event::LaneStopped { .. } => Some("stopped"),
                _ => None,
            })
            .collect();
        assert_eq!(transitions, ["started", "tripped", "stopped"], "{seen:?}");
    }

    /// A rebuild whose guard trips the new generation's latch and then fails is refused,
    /// and the lane keeps quoting on its previous config: no trip is told, since the lane
    /// that is quoting never tripped and the latch that did never ran.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuild_that_tripped_and_failed_tells_no_trip() {
        use crate::observe::{Event, Recorder, ReloadOutcome};
        let fx = Fixture::spawn("trip-failed-build").await;
        let (recorder, seen) = Recorder::new();
        let handle = tripwire::register(fx.updater())
            .observer(recorder)
            .start(fx.args(&[]));
        let ten = std::time::Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");

        // Partial: the rest of the change applied and stays, so the handle answers `Ok`
        // with the line that says which pair kept its previous config.
        let line = tokio::time::timeout(
            ten,
            handle.change(|config| {
                config.pairs[0]
                    .guards
                    .push(toml::from_str("kind = \"tripwire\"\nfail = true").unwrap());
            }),
        )
        .await
        .expect("answered")
        .expect("the rebuild fails, so the reload is partial, and the change stays");
        assert!(line.contains("1 failed"), "{line}");
        let quotes = fx.builder.count();
        fx.rpc.set_head(101);
        assert!(
            fx.builder.wait_for(quotes + 1, ten).await,
            "the lane still quotes on its previous config"
        );
        // In order, so a trip told during the build would be in by now.
        assert!(
            wait_for_event(&seen, |event| matches!(
                event,
                Event::Reload {
                    outcome: ReloadOutcome::Partial,
                    ..
                }
            ))
            .await,
            "{:?}",
            seen.lock().unwrap()
        );
        handle.shutdown();
        tokio::time::timeout(std::time::Duration::from_secs(20), handle.wait())
            .await
            .expect("stops")
            .expect("cleanly");
        let seen = seen.lock().unwrap().clone();
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, Event::Tripped { .. })),
            "{seen:?}"
        );
    }

    /// A run that ends normally (a shutdown, `--once`) lets each observer deliver what is
    /// already queued before it returns: the lane's `LaneStopped` from the drain on the
    /// way out, which `Event::LaneStopped` promises, reaches even an observer that takes a
    /// webhook's round trip over every event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_that_ends_normally_delivers_the_lanes_last_word() {
        use std::{
            sync::{Arc, Mutex},
            time::Duration,
        };

        use crate::{
            observe::{Event, Observer},
            pricing::BoxFuture,
        };

        struct Webhook(Arc<Mutex<Vec<Event>>>);
        impl Observer for Webhook {
            fn name(&self) -> &'static str {
                "webhook"
            }
            fn on_event<'a>(&'a mut self, event: &'a Event) -> BoxFuture<'a, ()> {
                let seen = Arc::clone(&self.0);
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    seen.lock().unwrap().push(event.clone());
                })
            }
        }

        let ten = Duration::from_secs(10);
        for once in [false, true] {
            let fx = Fixture::spawn(if once { "last-word-once" } else { "last-word" }).await;
            let seen = Arc::new(Mutex::new(Vec::new()));
            let handle = fx
                .updater()
                .observer(Webhook(Arc::clone(&seen)))
                .start(fx.args(if once { &["--once"] } else { &[] }));
            assert!(fx.builder.wait_for(1, ten).await, "the lane quotes");
            if once {
                // `--once` ends on the block it quoted passing.
                fx.rpc.set_head(101);
            } else {
                handle.shutdown();
            }
            let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait())
                .await
                .expect("ends")
                .expect("cleanly");
            assert_eq!(outcome, Outcome::Success);
            // Read at once: what the run did not deliver before it returned, it never will.
            let seen = seen.lock().unwrap().clone();
            assert!(
                matches!(seen.last(), Some(Event::LaneStopped { pair }) if pair == "USDC/USDT"),
                "once = {once}: {seen:?}"
            );
        }
    }

    /// `--mode node` adopts no lane through a `Service`, so it tells observers nothing: a
    /// binary that registered one is told so once, at startup, rather than left to wonder
    /// why its observer is quiet on an anvil or a fork.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn node_mode_tells_observers_nothing_and_says_so_once() {
        use std::time::Duration;

        use crate::observe::Recorder;
        // The run is awaited on this thread, so the lines its own body says come through
        // this thread's subscriber.
        let (said, subscriber) = crate::output::capturing();
        let _said = tracing::subscriber::set_default(subscriber);
        let fx = Fixture::spawn("node-observers").await;
        let (recorder, seen) = Recorder::new();
        let run = fx
            .updater()
            .observer(recorder)
            .shutdown_on(tokio::time::sleep(Duration::from_millis(300)))
            .run(fx.args(&["--mode", "node"]));
        let outcome = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
        assert_eq!(outcome, Outcome::Success);

        let notices: Vec<String> = said
            .lines()
            .into_iter()
            .map(|(_, line)| line)
            .filter(|line| line.contains("`recorder`"))
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("--mode node"), "{notices:?}");
        assert_eq!(*seen.lock().unwrap(), [], "told nothing");
    }

    /// A halt is an intent, in the file: a reload leaves it alone and only `resume` clears
    /// it. A trip is a judgement, on the latch: a reload leaves it too, and only the pair's
    /// re-arm clears it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_survives_a_reload_and_a_trip_does_not() {
        use std::{
            sync::{Arc, atomic::AtomicBool, atomic::Ordering},
            time::Duration,
        };
        let fx = Fixture::spawn_with("halt", "\n[[pairs.guards]]\nkind = \"kill\"\n").await;
        let killed = Arc::new(AtomicBool::new(false));
        let handle = kill::register(fx.updater(), &killed).start(fx.args(&[]));
        let ten = Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");

        // The halt: written to the file, applied by a reload, the quote withdrawn.
        let line = tokio::time::timeout(ten, handle.halt(fx.tokens, "risk desk says so"))
            .await
            .expect("the run answers")
            .expect("the halt is applied");
        assert!(line.contains("halted pair QU_TEST_KEY"), "{line}");
        let pair = fx.raw_pair();
        assert!(pair.halted, "the file carries the halt");
        assert_eq!(pair.halt_reason.as_deref(), Some("risk desk says so"));
        assert!(
            fx.wait_for_withdraw(ten).await,
            "the quote is withdrawn at the builder"
        );

        // A reload finds the file as it is and changes nothing: the halt stands.
        let line = tokio::time::timeout(ten, handle.reload())
            .await
            .expect("the run answers")
            .expect("an unchanged file reloads");
        assert!(line.contains("nothing to do"), "{line}");
        assert!(fx.raw_pair().halted, "a reload does not clear a halt");

        // Only a resume does, and resuming what is not halted is refused.
        let quotes = fx.builder.count();
        let line = tokio::time::timeout(ten, handle.resume(fx.tokens))
            .await
            .expect("the run answers")
            .expect("the resume is applied");
        assert!(line.contains("resumed pair QU_TEST_KEY"), "{line}");
        let pair = fx.raw_pair();
        assert!(!pair.halted && pair.halt_reason.is_none(), "{pair:?}");
        assert!(
            fx.builder.wait_for(quotes + 1, ten).await,
            "the lane quotes again"
        );
        let err = tokio::time::timeout(ten, handle.resume(fx.tokens))
            .await
            .expect("the run answers")
            .expect_err("nothing to resume");
        assert!(err.contains("not halted"), "{err}");

        // The trip: the guard halts the lane on the next block. A reload leaves it halted;
        // only its own re-arm brings it back, naming the mid it now trusts.
        killed.store(true, Ordering::SeqCst);
        fx.rpc.set_head(101);
        assert!(
            fx.wait_for_withdraw(ten).await,
            "the tripped lane withdraws"
        );
        killed.store(false, Ordering::SeqCst);
        let line = tokio::time::timeout(ten, handle.reload())
            .await
            .expect("the run answers")
            .expect("the reload applies");
        assert!(
            line.contains("nothing to do"),
            "a reload re-arms nothing: {line}"
        );
        let quotes = fx.builder.count();
        fx.rpc.set_head(102);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            fx.builder.received()[quotes..]
                .iter()
                .all(|frame| frame.tx.is_empty()),
            "the tripped lane stays halted through the reload"
        );
        // Nor does an edit of its own stanza bring it back: that is not someone deciding
        // they trust the feed again.
        tokio::time::timeout(
            ten,
            handle.change(|config| {
                config.pairs[0].min_mid = Some("0.5".to_owned());
            }),
        )
        .await
        .expect("answered")
        .expect("the edit applies");
        let quotes = fx.builder.count();
        fx.rpc.set_head(103);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            fx.builder.received()[quotes..]
                .iter()
                .all(|frame| frame.tx.is_empty()),
            "the tripped lane stays halted through an edit of its own stanza"
        );
        // Nor a halt and a resume: the trip outlives the halted lane.
        tokio::time::timeout(ten, handle.halt(fx.tokens, "desk"))
            .await
            .expect("answered")
            .expect("the halt applies");
        let resumed = tokio::time::timeout(ten, handle.resume(fx.tokens))
            .await
            .expect("answered")
            .expect("the resume applies");
        assert!(
            resumed.contains("left halted on its breaker"),
            "the resume says the trip still holds: {resumed}"
        );
        let quotes = fx.builder.count();
        fx.rpc.set_head(104);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            fx.builder.received()[quotes..]
                .iter()
                .all(|frame| frame.tx.is_empty()),
            "the tripped pair stays halted through a halt and a resume"
        );
        let quotes = fx.builder.count();
        let line = tokio::time::timeout(ten, handle.rearm(fx.tokens))
            .await
            .expect("the run answers")
            .expect("the re-arm applies");
        // A fixed-price pair has no market to trust a price from: the line names the trip
        // it cleared (`a_rearm_line_names_the_mid_it_trusts` covers a pair with a market).
        assert!(
            line.contains("1 added") && line.contains("re-armed, clearing the halt"),
            "started again by its re-arm, naming the trip it clears: {line}"
        );
        assert!(
            fx.builder.wait_for(quotes + 1, ten).await,
            "the re-armed lane quotes"
        );

        handle.shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
        assert_eq!(outcome, Outcome::Success);
    }

    /// A free port for a backoffice a test turns on by flag, and the flags that bind it.
    fn backoffice_flags() -> (u16, [String; 4]) {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let flags = [
            "--backoffice-ip".to_owned(),
            "127.0.0.1".to_owned(),
            "--backoffice-port".to_owned(),
            port.to_string(),
        ];
        (port, flags)
    }

    /// Waits until the backoffice answers: it is bound after the pairs start.
    async fn until_backoffice(port: u16) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while reqwest::get(format!("http://127.0.0.1:{port}/api/pairs"))
                .await
                .is_err()
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the backoffice is up within 10s");
    }

    /// The backoffice API a real run binds, by flag alone, reaches the real service through
    /// the shared config: a halt sent to it withdraws the lane's quote at the builder and
    /// lands in the file, a resume brings the lane back, and the API says what the pusher
    /// is doing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_backoffice_api_halts_and_resumes_a_running_pair() {
        use std::time::Duration;
        let fx = Fixture::spawn("api-halt").await;
        let (port, flags) = backoffice_flags();
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        let handle = fx.updater().start(fx.args(&flags));
        let ten = Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");
        until_backoffice(port).await;

        let api = format!("http://127.0.0.1:{port}/api");
        let client = reqwest::Client::new();
        let get = |path: &str| {
            let request = client.get(format!("{api}{path}"));
            async move {
                let body = request.send().await.unwrap().bytes().await.unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        let post = |path: &str| {
            let request = client
                .post(format!("{api}{path}"))
                .header("content-type", "application/json");
            async move {
                let response = request.send().await.unwrap();
                let status = response.status().as_u16();
                let body = response.bytes().await.unwrap();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                )
            }
        };
        assert_eq!(get("/pairs").await[0]["status"], "live");

        let (status, body) = post("/pairs/QU_TEST_KEY/halt").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "applied", "{body}");
        assert!(fx.wait_for_withdraw(ten).await, "the quote is withdrawn");
        assert!(fx.raw_pair().halted, "the file carries the halt");
        assert_eq!(get("/pairs/QU_TEST_KEY").await["status"], "halted");

        let quotes = fx.builder.count();
        let (status, body) = post("/pairs/QU_TEST_KEY/resume").await;
        assert_eq!(status, 200, "{body}");
        assert!(!fx.raw_pair().halted);
        fx.rpc.set_head(101);
        assert!(
            fx.builder.wait_for(quotes + 1, ten).await,
            "the lane quotes again"
        );

        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
    }

    /// HTTPS by flag, through the real startup: the backoffice is served over https://
    /// with the certificate given; and a certificate whose key is not its own refuses the
    /// run before it connects to anything, naming the file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_backoffice_is_served_over_https_by_flag() {
        use std::time::Duration;
        let fixture = |name: &str| crate::tls::tests::fixture(name).display().to_string();
        let fx = Fixture::spawn("api-https").await;
        let (port, flags) = backoffice_flags();
        let mut argv: Vec<String> = flags.to_vec();
        argv.extend([
            "--backoffice-tls-cert".to_owned(),
            fixture("a.crt"),
            "--backoffice-tls-key".to_owned(),
            fixture("a.key"),
        ]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let handle = fx.updater().start(fx.args(&argv));

        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let url = format!("https://127.0.0.1:{port}/api/pairs");
        let answer = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(answer) = client.get(&url).send().await {
                    break answer;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the backoffice answers over https:// within 10s");
        assert_eq!(answer.status().as_u16(), 200);
        let pairs: serde_json::Value =
            serde_json::from_slice(&answer.bytes().await.unwrap()).unwrap();
        assert_eq!(pairs[0]["pair"]["key_env"], "QU_TEST_KEY", "{pairs}");
        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");

        let (_, flags) = backoffice_flags();
        let mut argv: Vec<String> = flags.to_vec();
        argv.extend([
            "--backoffice-tls-cert".to_owned(),
            fixture("a.crt"),
            "--backoffice-tls-key".to_owned(),
            fixture("b.key"),
        ]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let refused = fx.updater().start(fx.args(&argv));
        let err = tokio::time::timeout(Duration::from_secs(10), refused.wait())
            .await
            .expect("refused at once")
            .expect_err("a key that is not the certificate's refuses the run");
        let err = format!("{err:#}");
        assert!(err.contains("a.crt") && err.contains("b.key"), "{err}");
    }

    /// A fresh host: no pairs in the file, and the backoffice turned on by flag alone. The
    /// run starts with nothing to quote, which only a backoffice makes allowed, and a pair
    /// added through the API is started and quotes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pair_added_through_the_api_to_an_empty_config_quotes() {
        use std::time::Duration;
        let fx = Fixture::spawn("api-empty").await;
        let text = std::fs::read_to_string(&fx.config).unwrap();
        let (pairs, builder) = (
            text.find("[[pairs]]").unwrap(),
            text.find("[[builder]]").unwrap(),
        );
        let empty = format!("{}{}", &text[..pairs], &text[builder..]).replacen(
            "\n\n[settings]",
            "\npairs = []\n\n[settings]",
            1,
        );
        std::fs::write(&fx.config, empty).unwrap();
        let (port, flags) = backoffice_flags();
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        let handle = fx.updater().start(fx.args(&flags));
        until_backoffice(port).await;

        let client = reqwest::Client::new();
        let pairs: serde_json::Value = serde_json::from_slice(
            &client
                .get(format!("http://127.0.0.1:{port}/api/pairs"))
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pairs, serde_json::json!([]));
        assert_eq!(fx.builder.count(), 0, "nothing quotes yet");

        // `unguarded`, as the fixture's own pair is: the pair streams nothing, and a fixed
        // price with no market is otherwise refused.
        let added = client
            .post(format!("http://127.0.0.1:{port}/api/pairs"))
            .header("content-type", "application/json")
            .body(
                serde_json::json!({
                    "tokens": [format!("{:#x}", fx.tokens.0), format!("{:#x}", fx.tokens.1)],
                    "key_env": "QU_TEST_KEY",
                    "pricing": {
                        "kind": "fixed",
                        "mid": "1.0001",
                        "delta": "0.0002",
                        "unguarded": true,
                    },
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        let status = added.status().as_u16();
        let body = String::from_utf8_lossy(&added.bytes().await.unwrap()).into_owned();
        assert_eq!(status, 201, "{body}");
        assert!(body.contains("\"applied\""), "{body}");
        assert!(
            fx.builder.wait_for(1, Duration::from_secs(10)).await,
            "the added pair quotes"
        );
        let written = fx.raw_pair();
        assert_eq!(written.key_env, "QU_TEST_KEY", "and is in the file");
        assert_eq!(
            written.pricing.get("unguarded"),
            Some(&toml::Value::Boolean(true)),
            "with the flag it was sent with, so the file still passes its checks"
        );

        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
    }

    /// A halt is not refused while a pair fails its checks. With
    /// the chain answering no `eth_call`, preflight cannot confirm any updater, so a reload
    /// is refused, as every halt used to be; the halt goes through all the same, the quote
    /// is withdrawn and the file keeps it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_is_not_refused_while_a_pair_fails_its_checks() {
        use std::time::Duration;
        let fx = Fixture::spawn("halt-failing-checks").await;
        let handle = fx.updater().start(fx.args(&[]));
        let ten = Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");

        fx.rpc.set_failing("eth_call", true);
        let refused = tokio::time::timeout(ten, handle.reload())
            .await
            .expect("answered")
            .expect_err("no updater can be confirmed, so a reload is refused");
        assert!(refused.contains("failed its checks"), "{refused}");

        let line = tokio::time::timeout(ten, handle.halt(fx.tokens, "desk"))
            .await
            .expect("answered")
            .expect("a halt is not refused for the checks");
        assert!(line.contains("halted pair"), "{line}");
        assert!(fx.wait_for_withdraw(ten).await, "the quote is withdrawn");
        assert!(fx.raw_pair().halted, "and the file keeps the halt");

        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
    }

    /// A halt does not wait on the chain. With the RPC slow to
    /// answer a read every reload makes, a reload is in flight for seconds, holding the
    /// config's edit lock and the service; a halt made meanwhile has the quote withdrawn at
    /// once, long before that reload is done, and is recorded after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_does_not_wait_for_a_reload_stuck_on_the_rpc() {
        use std::time::Duration;
        let fx = Fixture::spawn("halt-hung-rpc").await;
        let handle = std::sync::Arc::new(fx.updater().start(fx.args(&[])));
        let ten = Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");

        // Preflight's read of the key's balance: answered only past its 3s bound.
        fx.rpc.set_delay("eth_getBalance", Duration::from_secs(30));
        let asked = fx.rpc.calls("eth_getBalance").len();
        let reloading = tokio::spawn({
            let handle = std::sync::Arc::clone(&handle);
            async move { handle.reload().await }
        });
        assert!(
            fx.rpc
                .wait_for_calls("eth_getBalance", asked + 1, ten)
                .await,
            "the reload is waiting on the chain"
        );

        let halting = tokio::spawn({
            let (handle, tokens) = (std::sync::Arc::clone(&handle), fx.tokens);
            async move { handle.halt(tokens, "desk").await }
        });
        assert!(
            fx.wait_for_withdraw(Duration::from_secs(2)).await,
            "the quote is withdrawn while the reload still waits"
        );
        assert!(!reloading.is_finished(), "the reload is still in flight");

        let reloaded = tokio::time::timeout(ten, reloading)
            .await
            .expect("the reload ends");
        reloaded
            .unwrap()
            .expect("and applies, the read having timed out");
        let line = tokio::time::timeout(ten, halting)
            .await
            .expect("the halt is answered once its record is made")
            .unwrap()
            .expect("the halt applies");
        assert!(line.contains("halted pair"), "{line}");
        assert!(fx.raw_pair().halted);

        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
    }

    /// A halt beside a lane that fails every reload, because it never builds: the halt is
    /// not a reload, so that lane has no say in it. It applies, cleanly, the
    /// file keeps it, the quote is withdrawn, and the next reload, which fails that lane
    /// again, leaves the halted pair stopped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_sticks_when_another_lane_fails_its_reload() {
        use std::time::Duration;
        const ANVIL_KEY_1: &str =
            "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
        let fx = Fixture::spawn("halt-partial").await;
        let ten = Duration::from_secs(10);
        // A kind whose stanza checks out and whose build never does: the one way a lane can
        // fail its reload after the file was accepted, with no market dialled and no chain
        // read.
        #[derive(Clone, serde::Deserialize)]
        struct NoKeys {}
        let handle = shipped(crate::Updater::builder())
            .pricer_fn(
                "unbuildable",
                |_: NoKeys, _: &mut crate::pricing::BuildCtx| {
                    Err::<crate::pricing::FixedPricer, _>(eyre::eyre!("this kind never builds"))
                },
            )
            .key_lookup(|name| match name {
                "QU_TEST_KEY" => Some(ANVIL_KEY_0.to_owned()),
                "QU_TEST_KEY_B" => Some(ANVIL_KEY_1.to_owned()),
                _ => None,
            })
            .start(fx.args(&[]));
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");

        // A lane added on that kind, so its build fails at once (this change applies in
        // part) and the reload the halt asks for applies everywhere but there.
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();
        fx.rpc.set_symbol(weth, "WETH");
        let usdc = format!("{:#x}", fx.tokens.0);
        let added = tokio::time::timeout(
            ten,
            handle.change(|config| {
                config.pairs.push(
                    toml::from_str(&format!(
                        "tokens = [\"{weth:#x}\", \"{usdc}\"]\n\
                         key_env = \"QU_TEST_KEY_B\"\npricing = {{ kind = \"unbuildable\" }}"
                    ))
                    .unwrap(),
                );
            }),
        )
        .await
        .expect("answered")
        .expect("kept, though the new lane would not build");
        assert!(added.contains("1 failed"), "{added}");

        let line = tokio::time::timeout(ten, handle.halt(fx.tokens, "desk"))
            .await
            .expect("answered")
            .expect("the halt applies whatever another lane does");
        assert!(
            line.contains("halted pair") && line.contains("withdrawn at every builder"),
            "{line}"
        );
        assert!(
            !line.contains("failed"),
            "no reload, so no other lane in it: {line}"
        );
        assert!(fx.raw_pair().halted, "the file keeps the halt");
        assert!(fx.wait_for_withdraw(ten).await, "the lane was stopped");

        // And stays stopped: the next reload converges onto `halted = true`, the change
        // kept rather than dropped.
        let quoted = fx.builder.received().len();
        let _ = tokio::time::timeout(ten, handle.reload())
            .await
            .expect("answered");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            fx.builder.received()[quoted..]
                .iter()
                .all(|frame| frame.tx.is_empty()),
            "a reload restarted the halted lane"
        );

        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
    }

    /// An observer registered on the builder sees the run's transitions in order (a lane
    /// started, tripped and stopped, re-armed by its re-arm, halted by the handle) and one
    /// `Block` per block that passed, never one per tick, with the block's landing. None
    /// for the block a halt broke out of: it has not passed, and the generation the reload
    /// re-arms is the one that sees it pass and says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_arrive_at_transitions_and_once_per_block_never_per_tick() {
        use std::{
            collections::BTreeSet,
            sync::{Arc, Mutex, atomic::AtomicBool, atomic::Ordering},
            time::Duration,
        };

        use crate::{
            guard::Cause,
            observe::{BlockOutcome, Event, Observer, ReloadOutcome},
            pricing::BoxFuture,
        };

        struct Recorder(Arc<Mutex<Vec<Event>>>);
        impl Observer for Recorder {
            fn name(&self) -> &'static str {
                "recorder"
            }
            fn on_event<'a>(&'a mut self, event: &'a Event) -> BoxFuture<'a, ()> {
                let seen = Arc::clone(&self.0);
                Box::pin(async move { seen.lock().unwrap().push(event.clone()) })
            }
        }

        let fx = Fixture::spawn_with("observe", "\n[[pairs.guards]]\nkind = \"kill\"\n").await;
        let killed = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handle = kill::register(fx.updater(), &killed)
            .observer(Recorder(Arc::clone(&seen)))
            .start(fx.args(&[]));
        let ten = Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "block 100 is quoted");
        fx.rpc.set_head(101);
        assert!(fx.builder.wait_for(2, ten).await, "block 101 is quoted");

        // The trip, on the next block; then its re-arm.
        killed.store(true, Ordering::SeqCst);
        fx.rpc.set_head(102);
        assert!(
            fx.wait_for_withdraw(ten).await,
            "the tripped lane withdraws"
        );
        killed.store(false, Ordering::SeqCst);
        let quotes = fx.builder.count();
        let line = tokio::time::timeout(ten, handle.rearm(fx.tokens))
            .await
            .expect("answered")
            .expect("re-arms");
        assert!(line.contains("1 restarted"), "{line}");
        assert!(
            fx.builder.wait_for(quotes + 1, ten).await,
            "the lane quotes again"
        );
        // Block 103, the one the trip broke out of (the head stayed at 102 since), now
        // passes for the re-armed lane. Waited for on the observer: the builder's count
        // includes its own re-sends, so it says nothing about a block.
        fx.rpc.set_head(103);
        assert!(
            wait_for_event(&seen, |event| matches!(
                event,
                Event::Block {
                    block: 103,
                    outcome: BlockOutcome::Quoted { .. },
                    ..
                }
            ))
            .await,
            "block 103 passes quoted: {:?}",
            seen.lock().unwrap()
        );

        // A halt through the handle, then shutdown.
        tokio::time::timeout(ten, handle.halt(fx.tokens, "desk"))
            .await
            .expect("answered")
            .expect("halts");
        assert!(fx.wait_for_withdraw(ten).await, "the halted lane withdraws");
        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops")
            .expect("cleanly");

        let seen = seen.lock().unwrap().clone();
        let transitions: Vec<&str> = seen
            .iter()
            .filter_map(|event| match event {
                Event::LaneStarted { .. } => Some("started"),
                Event::LaneStopped { .. } => Some("stopped"),
                Event::Tripped { source, cause, .. } => {
                    assert_eq!((*source, *cause), ("kill", Cause::Guard));
                    Some("tripped")
                }
                Event::Rearmed { .. } => Some("rearmed"),
                Event::Reload { outcome } => {
                    assert_eq!(*outcome, ReloadOutcome::Applied);
                    Some("reload")
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            transitions,
            // The halt last: its lane stopped, and no reload, which a halt is not.
            [
                "started", "tripped", "stopped", "started", "rearmed", "reload", "stopped"
            ],
            "{seen:?}"
        );

        // Blocks: one event per block, none per tick, and the quoted ones say what.
        let blocks: Vec<(u64, &BlockOutcome)> = seen
            .iter()
            .filter_map(|event| match event {
                Event::Block { block, outcome, .. } => Some((*block, outcome)),
                _ => None,
            })
            .collect();
        let distinct: BTreeSet<u64> = blocks.iter().map(|(block, _)| *block).collect();
        assert_eq!(
            blocks.len(),
            distinct.len(),
            "one Block per block: {blocks:?}"
        );
        // The lane quotes for the head's successor, so block 101 is the first that passes
        // with a quote standing. The kill switch tripped on 103 before it passed, so the
        // tripped generation said nothing of it (the trip is the `Tripped` above) and the
        // re-armed one, which quoted it, said it passed: once, which the count above holds
        // to.
        assert!(
            blocks
                .iter()
                .any(|(block, outcome)| *block == 101
                    && matches!(outcome, BlockOutcome::Quoted { .. })),
            "{blocks:?}"
        );
        assert!(
            !blocks
                .iter()
                .any(|(_, outcome)| matches!(outcome, BlockOutcome::Withdrawn { .. })),
            "no block passed withdrawn: {blocks:?}"
        );
        assert!(
            seen.iter()
                .any(|event| matches!(event, Event::Landing { .. })),
            "each block's read-back is reported"
        );
    }

    /// `trip_source{pair,source,cause}` is what the breaker page's annotation points the
    /// operator at, so it must say what is tripped *now*: 1 from the trip, 0 once a reload
    /// re-arms the lane, and no reading at all once the lane is gone, exactly as every
    /// other gauge of a removed pair. The guard's presence gauge goes with the lane too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rearm_lowers_trip_source_and_a_removal_retires_it() {
        use std::{
            sync::{Arc, atomic::AtomicBool, atomic::Ordering},
            time::Duration,
        };
        let fx = Fixture::spawn_with("trip-source", "\n[[pairs.guards]]\nkind = \"kill\"\n").await;
        // A port of this test's own: the exporter's address is not read back from the run.
        let metrics_addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let killed = Arc::new(AtomicBool::new(false));
        let handle = kill::register(fx.updater(), &killed).start(fx.args_at(&metrics_addr, &[]));
        let ten = Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");
        let series = |text: &str, name: &str| -> Option<String> {
            text.lines()
                .find(|line| line.starts_with(name) && line.contains(r#"pair="USDC/USDT""#))
                .map(str::to_owned)
        };
        let scrape = || async {
            reqwest::get(format!("http://{metrics_addr}/metrics"))
                .await
                .expect("the exporter answers")
                .text()
                .await
                .unwrap()
        };

        killed.store(true, Ordering::SeqCst);
        fx.rpc.set_head(101);
        assert!(
            fx.wait_for_withdraw(ten).await,
            "the tripped lane withdraws"
        );
        let text = scrape().await;
        let tripped = series(&text, "quote_updater_trip_source").expect("recorded at the trip");
        assert!(
            tripped.contains(r#"source="kill""#)
                && tripped.contains(r#"cause="guard""#)
                && tripped.ends_with(" 1"),
            "{tripped}"
        );

        killed.store(false, Ordering::SeqCst);
        tokio::time::timeout(ten, handle.rearm(fx.tokens))
            .await
            .expect("answered")
            .expect("re-arms");
        let text = scrape().await;
        let rearmed = series(&text, "quote_updater_trip_source").unwrap();
        assert!(
            rearmed.ends_with(" 0"),
            "re-armed, so nothing is tripped now: {rearmed}"
        );
        assert!(
            series(&text, "quote_updater_guards")
                .unwrap()
                .ends_with(" 1")
        );

        tokio::time::timeout(ten, handle.halt(fx.tokens, "desk"))
            .await
            .expect("answered")
            .expect("halts");
        assert!(fx.wait_for_withdraw(ten).await, "the halted lane withdraws");
        let text = scrape().await;
        for name in ["quote_updater_trip_source", "quote_updater_guards"] {
            let line = series(&text, name).unwrap();
            assert!(line.ends_with(" NaN"), "the lane is gone: {line}");
        }

        handle.shutdown();
        tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops")
            .expect("cleanly");
    }

    /// A halt and a reload issued together: both are answered, whichever the service takes
    /// first, and the pair ends halted and silent. A reload taken first, before the halt is
    /// recorded, does not start the pair quoting again: its kill switch is already set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_halt_and_a_reload_at_once_leave_the_pair_halted() {
        use std::time::Duration;
        let fx = Fixture::spawn("halt-race").await;
        let handle = fx.updater().start(fx.args(&[]));
        let ten = Duration::from_secs(10);
        assert!(fx.builder.wait_for(1, ten).await, "the lane quotes first");

        let both = tokio::join!(handle.halt(fx.tokens, "desk"), handle.reload());
        let (halt, reload) = tokio::time::timeout(ten, async { both })
            .await
            .expect("both answered");
        let halt = halt.expect("the halt is applied whichever ran first");
        reload.expect("the reload is answered whichever ran first");
        assert!(halt.contains("halted pair"), "{halt}");
        assert!(fx.raw_pair().halted);
        assert!(
            fx.wait_for_withdraw(ten).await,
            "the quote is withdrawn at the builder"
        );
        // Whichever came first, nothing quotes again: a reload that ran before the halt
        // was recorded found the kill switch set on the lane.
        let quoted = fx.builder.received().len();
        fx.rpc.set_head(101);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            fx.builder.received()[quoted..]
                .iter()
                .all(|frame| frame.tx.is_empty()),
            "the halted pair quoted again"
        );

        handle.shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait())
            .await
            .expect("stops within 20s")
            .expect("runs and stops cleanly");
        assert_eq!(outcome, Outcome::Success);
    }

    /// A pricing kind registered through the public builder, as a downstream binary does it,
    /// and judged the same way by `--check` and by the run.
    mod custom_through_the_builder {
        use std::{sync::Arc, time::Duration};

        use super::*;
        use crate::pricing::{
            BoxFuture, BuildCtx, DiagHandle, Diagnostics, Factory, PairShape, Pricer, PricerOutput,
            Refusal, RefusalHandle, TickCtx,
        };

        #[derive(Clone, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct FlatCfg {
            #[serde(default)]
            refuse: bool,
        }

        /// A fixed [delta, mid], so the pair needs no feed and the test no Binance.
        struct Flat;

        impl Pricer for Flat {
            fn price(&mut self, _: &TickCtx, _: &mut Diagnostics) -> Result<PricerOutput, Refusal> {
                Ok(PricerOutput::new(U256::exp10(14), U256::exp10(18)))
            }
        }

        /// `Flat`, after setting a diagnostic and reading it back: it refuses when the tick's
        /// buffer had no slot for what its build declared.
        struct Echo {
            seen: DiagHandle,
            unseen: RefusalHandle,
        }

        impl Pricer for Echo {
            fn price(
                &mut self,
                tick: &TickCtx,
                out: &mut Diagnostics,
            ) -> Result<PricerOutput, Refusal> {
                out.set(&self.seen, 1.0);
                if out.get(&self.seen).is_none() {
                    return Err(Refusal::new(&self.unseen, "the diagnostic it set is gone"));
                }
                Flat.price(tick, out)
            }
        }

        /// `Flat` behind a `validate` that refuses a stanza saying `refuse`.
        struct Picky;

        impl Factory for Picky {
            type Config = FlatCfg;
            type Pricer = Flat;

            fn validate(&self, cfg: &FlatCfg, _: &PairShape) -> eyre::Result<()> {
                eyre::ensure!(!cfg.refuse, "refuse is set");
                Ok(())
            }

            fn build<'a>(
                &'a self,
                _: &'a FlatCfg,
                _: &'a mut BuildCtx,
            ) -> BoxFuture<'a, eyre::Result<Flat>> {
                Box::pin(async { Ok(Flat) })
            }
        }

        /// The mock chain and builder, and a one-pair file whose `[pairs.pricing]` is
        /// `stanza`.
        async fn setup(
            name: &str,
            stanza: &str,
        ) -> (
            crate::rpc_mock::MockRpc,
            crate::builder::mock::Mock,
            std::path::PathBuf,
        ) {
            let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                .parse()
                .unwrap();
            let usdt: Address = "0xdAC17F958D2ee523a2206206994597C13D831ec7"
                .parse()
                .unwrap();
            let rpc = crate::rpc_mock::MockRpc::spawn(100).await;
            rpc.set_symbol(usdc, "USDC");
            rpc.set_symbol(usdt, "USDT");
            rpc.set_vault(Address::repeat_byte(0xaa));
            rpc.set_balance(Address::repeat_byte(0xaa), U256::exp10(24));
            let builder = crate::builder::mock::spawn(crate::builder::mock::Behaviour::Ack).await;
            let dir = std::env::temp_dir().join(format!("qu-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("config.toml"),
                format!(
                    r#"target = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"

[settings]
rpc_url = "{rpc}"

[[pairs]]
tokens  = ["{usdc:#x}", "{usdt:#x}"]
key_env = "QU_TEST_KEY"

[pairs.pricing]
{stanza}

[[builder]]
name = "mock"
endpoint = "{ws}"
api_key = "k"
"#,
                    rpc = rpc.url,
                    ws = builder.url,
                ),
            )
            .unwrap();
            (rpc, builder, dir)
        }

        fn args(dir: &std::path::Path, extra: &[&str]) -> crate::Args {
            let config = dir.join("config.toml");
            let mut argv = vec![
                "quote-updater",
                "--config",
                config.to_str().unwrap(),
                "--metrics-addr",
                "127.0.0.1:0",
            ];
            argv.extend_from_slice(extra);
            crate::Args::try_parse_from(argv).unwrap()
        }

        fn key(name: &str) -> Option<String> {
            (name == "QU_TEST_KEY").then(|| ANVIL_KEY_0.to_owned())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_kind_registered_with_pricer_fn_quotes_through_run() {
            let (_rpc, builder, dir) = setup("custom-run", r#"kind = "flat""#).await;
            let builder = Arc::new(builder);
            let seen = Arc::clone(&builder);
            let run = crate::Updater::builder()
                .pricer_fn("flat", |_: FlatCfg, ctx: &mut BuildCtx| {
                    ctx.diagnostic("seen")?;
                    Ok(Flat)
                })
                .key_lookup(key)
                .shutdown_on(async move {
                    seen.wait_for(1, Duration::from_secs(10)).await;
                })
                .run(args(&dir, &[]));
            let outcome = tokio::time::timeout(Duration::from_secs(20), run)
                .await
                .expect("stops within 20s")
                .expect("runs and stops cleanly");
            assert_eq!(outcome, Outcome::Success);
            assert!(
                builder.count() >= 1,
                "the custom lane quoted to the builder"
            );
            std::fs::remove_dir_all(&dir).ok();
        }

        /// `--check` previews with a diagnostics buffer sized for what the build declared, as
        /// the run does, so a pricer reading back its own diagnostic sees the same there.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn check_previews_with_the_diagnostics_the_build_declared() {
            let (_rpc, _builder, dir) = setup("custom-check-diag", r#"kind = "echo""#).await;
            let checked = crate::Updater::builder()
                .pricer_fn("echo", |_: FlatCfg, ctx: &mut BuildCtx| {
                    Ok(Echo {
                        seen: ctx.diagnostic("seen")?,
                        unseen: ctx.refusal("unseen")?,
                    })
                })
                .key_lookup(key)
                .run(args(&dir, &["--check"]))
                .await
                .expect("--check reports, it does not error");
            assert_eq!(checked, Outcome::Success);
            std::fs::remove_dir_all(&dir).ok();
        }

        /// `--check` exists to catch what the run would refuse: a stanza its kind's
        /// `validate` rejects fails the check, not only the start.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn check_refuses_a_stanza_the_runs_validate_refuses() {
            let (_rpc, _builder, dir) =
                setup("custom-check", "kind = \"picky\"\nrefuse = true").await;
            let updater = || {
                crate::Updater::builder()
                    .pricer("picky", Picky)
                    .key_lookup(key)
            };
            let checked = updater()
                .run(args(&dir, &["--check"]))
                .await
                .expect("--check reports, it does not error");
            assert_eq!(checked, Outcome::CheckFailed);
            let run = tokio::time::timeout(Duration::from_secs(20), updater().run(args(&dir, &[])))
                .await
                .expect("refused, not left running");
            let err = format!("{:#}", run.expect_err("the run refuses it"));
            assert!(err.contains("refuse is set"), "{err}");
            std::fs::remove_dir_all(&dir).ok();
        }
    }
}

//! Process-wide crash reporting for VNT Remote executables.

use sentry::{
    integrations::{
        backtrace::{current_stacktrace, ProcessStacktraceIntegration},
        minidump::MinidumpIntegration,
        panic::PanicIntegration,
    },
    protocol::{Event, Exception, Mechanism},
    transports::UreqHttpTransportOptions,
    ClientInitGuard, ClientOptions, Level, Transport, TransportFactory, TransportOptions,
};
use std::{env, fs, panic::PanicHookInfo, sync::Arc, time::Duration};

const REPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Call at the start of main, before creating threads or acquiring the instance lock.
/// The native crash reporter re-executes this binary and exits inside sentry::init.
#[must_use]
pub fn init(component: &'static str) -> Option<ClientInitGuard> {
    // An explicitly empty runtime value disables even a DSN embedded in a release.
    let dsn =
        env::var_os("SENTRY_DSN").or_else(|| option_env!("VNT_SENTRY_DSN").map(Into::into))?;
    let dsn = dsn.to_str()?.trim().parse().ok()?;

    let mut options = client_options(component);
    options.dsn = Some(dsn);
    if let Some(integration) = native_crashes() {
        options = options.add_integration(integration);
    }
    Some(sentry::init(options))
}

fn client_options(component: &'static str) -> ClientOptions {
    ClientOptions::new()
        .release(concat!("vnt-remote@", env!("CARGO_PKG_VERSION")))
        .default_integrations(false)
        .send_default_pii(false)
        .shutdown_timeout(REPORT_TIMEOUT)
        .transport(CrashTransport)
        .add_integration(PanicIntegration::new().add_extractor(|info| Some(panic_event(info))))
        .add_integration(ProcessStacktraceIntegration::new())
        .before_send(move |mut event| {
            if event.level != Level::Fatal {
                return None;
            }
            event.tags.insert("component".into(), component.into());
            event.tags.insert("os".into(), env::consts::OS.into());
            event.tags.insert("arch".into(), env::consts::ARCH.into());
            Some(event)
        })
}

fn panic_event(info: &PanicHookInfo<'_>) -> Event<'static> {
    // Panic payloads can contain remote data or credentials. The call site is
    // available even when the release binary has been stripped of symbols.
    let location = info.location().map(|site| {
        let file = site.file().rsplit(['/', '\\']).next().unwrap_or_default();
        format!("{file}:{}:{}", site.line(), site.column())
    });
    let mut stacktrace = current_stacktrace();
    if let Some(trace) = &mut stacktrace {
        // Sentry orders frames from oldest to newest. Stop at the caller of
        // the panic machinery so the reporter itself cannot group all panics.
        if let Some(index) = trace.frames.iter().position(|frame| {
            frame.function.as_deref().is_some_and(|name| {
                name.starts_with("core::panicking::panic")
                    || name.starts_with("std::panicking::begin_panic")
                    || name.starts_with("sentry_panic::")
            })
        }) {
            trace.frames.truncate(index);
        }
        for frame in &mut trace.frames {
            frame.abs_path = None;
        }
    }
    let exception = Exception {
        ty: "panic".into(),
        value: location,
        stacktrace,
        mechanism: Some(Mechanism {
            ty: "panic".into(),
            handled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    Event {
        level: Level::Fatal,
        exception: vec![exception].into(),
        ..Default::default()
    }
}

fn native_crashes() -> Option<MinidumpIntegration> {
    // A minidump may include session memory. Require a separate opt-in and
    // keep the temporary dump out of the shared temp and exported log dirs.
    if env::var_os("VNT_SENTRY_MINIDUMPS").as_deref()? != "1" {
        return None;
    }
    let directory = dirs::cache_dir()?.join("vnt-remote/crashes");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&directory).ok()?;
    Some(
        MinidumpIntegration::new()
            .inherit_args(false)
            .crashes_dir(directory)
            .flush_timeout(REPORT_TIMEOUT),
    )
}

// The SDK joins its transport thread during shutdown. Bound the HTTP request
// itself as well as the wait for the event queue to drain.
struct CrashTransport;

impl TransportFactory for CrashTransport {
    fn create_transport_with_options(&self, options: TransportOptions) -> Arc<dyn Transport> {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(REPORT_TIMEOUT))
            .max_redirects(0)
            .build()
            .new_agent();
        let transport = UreqHttpTransportOptions::from(options)
            .with_agent(agent)
            .build();
        Arc::new(transport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_panics_are_reported_and_the_payload_stays_local() {
        let events = sentry::test::with_captured_events_options(
            || {
                sentry::capture_message("connection closed", Level::Error);
                let _ = std::panic::catch_unwind(|| panic!("private clipboard contents"));
            },
            client_options("vnt-service"),
        );
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.level, Level::Fatal);
        assert_eq!(event.tags["component"], "vnt-service");
        assert!(event.server_name.is_none());
        assert!(event.message.is_none());
        let panic = &event.exception.values[0];
        assert_eq!(panic.ty, "panic");
        assert!(panic.value.as_deref().unwrap().starts_with("lib.rs:"));
        let frames = &panic.stacktrace.as_ref().unwrap().frames;
        assert!(!frames.is_empty());
        assert!(frames.iter().all(|frame| frame.abs_path.is_none()));
        assert!(frames.iter().all(|frame| !frame
            .function
            .as_deref()
            .is_some_and(|name| name.contains("vnt_crash::panic_event"))));
    }
}

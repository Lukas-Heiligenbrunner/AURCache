use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

/// The levels of the libraries that log too much. Rocket logs each
/// listener's launch at warn, and the info line before each launch already
/// gives the listener's address. `LOG_LEVEL` comes after these levels, so it
/// can override them.
const LIBRARY_LEVELS: &str = "rocket=warn,rocket::launch=error,hyper::proto=warn";

pub fn init_logger() {
    let log_level = aurcache_common::server_env::LOG_LEVEL
        .get()
        .unwrap_or_default();
    let env_filter = env_filter(&log_level);

    let use_color = aurcache_common::server_env::LOG_STYLE
        .get()
        .map_or(true, |s| s != "never");

    #[cfg(debug_assertions)]
    let formatter = fmt::layer().with_target(true).with_ansi(use_color).pretty();

    // print the compact version when in release mode
    #[cfg(not(debug_assertions))]
    let formatter = fmt::layer()
        .with_target(true)
        .with_ansi(use_color)
        .compact();

    tracing_subscriber::registry()
        .with(env_filter)
        .with(formatter)
        .init();
}

/// The filter for `log_level`, the value of `LOG_LEVEL`, after `info` and the
/// library levels. A later directive for the same target replaces an earlier
/// one. `parse_lossy` prints each invalid directive to stderr and ignores it.
fn env_filter(log_level: &str) -> EnvFilter {
    EnvFilter::builder().parse_lossy(format!("info,{LIBRARY_LEVELS},{log_level}"))
}

#[cfg(test)]
mod tests {
    use super::env_filter;
    use std::sync::{Arc, Mutex};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry;

    /// The target of each event that passes the filter.
    #[derive(Clone, Default)]
    struct Targets(Arc<Mutex<Vec<String>>>);

    impl<S: Subscriber> Layer<S> for Targets {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            let target = event.metadata().target().to_string();
            self.0.lock().unwrap().push(target);
        }
    }

    /// Held while a test's filter is installed. tracing caches for the whole
    /// process whether an event is shown, and with two filters at once it can
    /// cache the answer of the wrong one.
    static ONE_FILTER: Mutex<()> = Mutex::new(());

    /// The targets of the events that `log_level` shows, out of a launch,
    /// a request, a Shield warning, a handler error, an info line of AURCache
    /// and a debug line of AURCache.
    fn shown(log_level: &str) -> Vec<String> {
        let _guard = ONE_FILTER.lock().unwrap();
        let shown = Targets::default();
        let subscriber = registry().with(env_filter(log_level)).with(shown.clone());
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "rocket::launch", "Rocket has launched from http://0.0.0.0:8080");
            tracing::info!(target: "rocket::launch::_", "address: 0.0.0.0");
            tracing::info!(target: "rocket::server", "GET /api/health");
            tracing::warn!(target: "rocket::shield::shield", "Shield: response contains a header.");
            tracing::error!(target: "rocket::server", "Handler panicked.");
            tracing::info!(target: "aurcache", "Starting the pacman repository");
            tracing::debug!(target: "aurcache::debug", "Checking the pacman repository");
        });
        shown.0.lock().unwrap().clone()
    }

    #[test]
    fn rocket_launch_lines_are_hidden_but_not_its_warnings() {
        assert_eq!(
            shown(""),
            ["rocket::shield::shield", "rocket::server", "aurcache"]
        );
    }

    #[test]
    fn log_level_overrides_the_library_levels() {
        assert_eq!(
            shown("warn,rocket::launch=info"),
            [
                "rocket::launch",
                "rocket::launch::_",
                "rocket::shield::shield",
                "rocket::server"
            ]
        );
    }

    #[test]
    fn empty_log_level_is_the_default() {
        assert_eq!(shown(""), shown("info"));
    }

    #[test]
    fn log_level_without_a_level_keeps_info() {
        // A word that is not a level names a target.
        assert!(shown("verbose").contains(&"aurcache".to_string()));
        // An invalid directive is ignored.
        assert!(shown("aurcache=verbose").contains(&"aurcache".to_string()));
    }

    #[test]
    fn log_level_overrides_info() {
        assert!(!shown("warn").contains(&"aurcache".to_string()));
        assert!(shown("debug").contains(&"aurcache::debug".to_string()));
    }
}

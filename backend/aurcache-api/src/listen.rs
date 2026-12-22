//! Where the server's three listeners accept connections.
//!
//! Each listener binds every interface on its default port unless its
//! variables say otherwise. The values are read once at startup, before
//! anything else runs. An address that is not one stops the server with the
//! variable's name, rather than leaving one listener somewhere nobody asked
//! for. A port that is not one means the default port, with a warning.

use aurcache_common::ports;
use aurcache_common::server_env::{
    AURCACHE_HTTP_LISTEN_ADDRESS, AURCACHE_HTTP_PORT, AURCACHE_REPO_LISTEN_ADDRESS,
    AURCACHE_REPO_PORT, AURCACHE_WORKER_LISTEN_ADDRESS, AURCACHE_WORKER_PORT, Var,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// What a listener binds when its variable is unset: every IPv4 interface.
pub const DEFAULT_LISTEN_ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

/// Where each listener accepts connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListenAddresses {
    /// The web UI and the API: `AURCACHE_HTTP_LISTEN_ADDRESS`,
    /// `AURCACHE_HTTP_PORT`.
    pub api: SocketAddr,
    /// The pacman repository: `AURCACHE_REPO_LISTEN_ADDRESS`,
    /// `AURCACHE_REPO_PORT`.
    pub repo: SocketAddr,
    /// The worker protocol: `AURCACHE_WORKER_LISTEN_ADDRESS`,
    /// `AURCACHE_WORKER_PORT`.
    pub worker: SocketAddr,
}

impl Default for ListenAddresses {
    /// Every IPv4 interface, on the default ports.
    fn default() -> Self {
        Self {
            api: SocketAddr::new(DEFAULT_LISTEN_ADDRESS, ports::AURCACHE_HTTP_PORT),
            repo: SocketAddr::new(DEFAULT_LISTEN_ADDRESS, ports::AURCACHE_REPO_PORT),
            worker: SocketAddr::new(DEFAULT_LISTEN_ADDRESS, ports::AURCACHE_WORKER_PORT),
        }
    }
}

impl ListenAddresses {
    /// What the environment names, the default for anything it leaves unset
    /// or empty.
    pub fn from_env() -> Result<Self, InvalidListenSetting> {
        let defaults = Self::default();
        Ok(Self {
            api: read(
                AURCACHE_HTTP_LISTEN_ADDRESS,
                AURCACHE_HTTP_PORT,
                defaults.api,
            )?,
            repo: read(
                AURCACHE_REPO_LISTEN_ADDRESS,
                AURCACHE_REPO_PORT,
                defaults.repo,
            )?,
            worker: read(
                AURCACHE_WORKER_LISTEN_ADDRESS,
                AURCACHE_WORKER_PORT,
                defaults.worker,
            )?,
        })
    }
}

/// A listener address variable whose value is not an IP address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidListenSetting {
    pub var: Var,
    pub value: String,
}

impl std::fmt::Display for InvalidListenSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { var, value } = self;
        write!(
            f,
            "{var} is `{value}`, which is not an IP address; expected one such as \
             `0.0.0.0`, `127.0.0.1`, `::` or `::1`, without a port"
        )
    }
}

impl std::error::Error for InvalidListenSetting {}

fn read(address: Var, port: Var, default: SocketAddr) -> Result<SocketAddr, InvalidListenSetting> {
    let port =
        parse_port(port, port.get().ok().as_deref(), default.port()).unwrap_or_else(|ignored| {
            tracing::warn!("{ignored}");
            ignored.default
        });
    Ok(SocketAddr::new(
        parse_address(address, address.get().ok().as_deref(), default.ip())?,
        port,
    ))
}

/// `value` with surrounding whitespace removed, or `None` when that leaves
/// nothing. Unset and blank both mean the default, so a compose file can pass
/// a variable through without a value of its own.
fn given(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// `value` as `var`'s address, `default` when it gives none.
fn parse_address(
    var: Var,
    value: Option<&str>,
    default: IpAddr,
) -> Result<IpAddr, InvalidListenSetting> {
    let Some(value) = given(value) else {
        return Ok(default);
    };
    value.parse().map_err(|_| InvalidListenSetting {
        var,
        value: value.to_string(),
    })
}

/// `value` as `var`'s port, `default` when it gives none.
///
/// Port 0 is not a port here: it asks the system for any free port, which no
/// client could then be told about.
fn parse_port(var: Var, value: Option<&str>, default: u16) -> Result<u16, IgnoredPort> {
    let Some(value) = given(value) else {
        return Ok(default);
    };
    match value.parse::<u16>() {
        Ok(port) if port != 0 => Ok(port),
        _ => Err(IgnoredPort {
            var,
            value: value.to_string(),
            default,
        }),
    }
}

/// A port variable whose value is not a port, so the listener takes the
/// default port instead.
///
/// Kubernetes gives each pod `<SERVICE>_PORT=tcp://<ip>:<port>` for every
/// Service in its namespace, unless the pod sets `enableServiceLinks: false`.
/// A Service named `aurcache-worker` thus sets `AURCACHE_WORKER_PORT`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IgnoredPort {
    var: Var,
    value: String,
    /// The port used instead.
    default: u16,
}

/// The protocols that Kubernetes writes at the start of a service link.
const SERVICE_LINK_SCHEMES: [&str; 3] = ["tcp://", "udp://", "sctp://"];

impl IgnoredPort {
    /// Whether the value has the form that Kubernetes gives a service link.
    fn is_service_link(&self) -> bool {
        SERVICE_LINK_SCHEMES
            .iter()
            .any(|scheme| self.value.starts_with(scheme))
    }

    /// The Service that would set the variable: its name without `_PORT`, in
    /// lower case, with `-` for `_`.
    fn service(&self) -> String {
        let name = self.var.name();
        name.strip_suffix("_PORT")
            .unwrap_or(name)
            .to_lowercase()
            .replace('_', "-")
    }
}

impl std::fmt::Display for IgnoredPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            var,
            value,
            default,
        } = self;
        write!(
            f,
            "{var} is `{value}`, which is not a port, so the server uses the default port, \
             {default}. To remove this warning, set {var} to a port number from 1 to 65535."
        )?;
        if self.is_service_link() {
            write!(
                f,
                " Kubernetes sets this value for a Service named `{service}`. To stop that, \
                 set `enableServiceLinks: false` in the pod spec. See \
                 {docs}/Configuration/environment-variables#kubernetes-service-links",
                service = self.service(),
                docs = aurcache_common::docs::URL,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_LISTEN_ADDRESS, IgnoredPort, InvalidListenSetting, ListenAddresses, parse_address,
        parse_port,
    };
    use aurcache_common::server_env::AURCACHE_WORKER_PORT;
    use aurcache_common::server_env::{AURCACHE_HTTP_LISTEN_ADDRESS, AURCACHE_REPO_PORT};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    fn address(value: &str) -> IpAddr {
        parse_address(
            AURCACHE_HTTP_LISTEN_ADDRESS,
            Some(value),
            DEFAULT_LISTEN_ADDRESS,
        )
        .expect("an address")
    }

    fn port(value: &str) -> u16 {
        parse_port(AURCACHE_REPO_PORT, Some(value), 8081).expect("a port")
    }

    #[test]
    fn the_defaults_are_every_ipv4_interface_on_the_usual_ports() {
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        assert_eq!(DEFAULT_LISTEN_ADDRESS, any);
        assert_eq!(
            ListenAddresses::default(),
            ListenAddresses {
                api: SocketAddr::new(any, 8080),
                repo: SocketAddr::new(any, 8081),
                worker: SocketAddr::new(any, 8083),
            }
        );
    }

    #[test]
    fn unset_or_blank_is_the_default() {
        let default = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert_eq!(
            parse_address(AURCACHE_HTTP_LISTEN_ADDRESS, None, default),
            Ok(default)
        );
        assert_eq!(
            parse_address(AURCACHE_HTTP_LISTEN_ADDRESS, Some(" "), default),
            Ok(default)
        );
        assert_eq!(parse_port(AURCACHE_REPO_PORT, None, 9000), Ok(9000));
        assert_eq!(parse_port(AURCACHE_REPO_PORT, Some(""), 9000), Ok(9000));
    }

    #[test]
    fn takes_ipv4() {
        assert_eq!(address("127.0.0.1"), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(
            address(" 192.168.1.20 "),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))
        );
    }

    #[test]
    fn takes_ipv6() {
        assert_eq!(address("::"), IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        assert_eq!(address("::1"), IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(
            address("fd00::20"),
            IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0x20))
        );
    }

    #[test]
    fn takes_a_port() {
        assert_eq!(port("1"), 1);
        assert_eq!(port(" 9081 "), 9081);
        assert_eq!(port("65535"), 65535);
    }

    /// A host name, a port or brackets are refused rather than ignored, and
    /// the refusal names the variable so the operator knows which to fix.
    #[test]
    fn refuses_an_address_that_is_not_one_naming_the_variable() {
        for value in ["localhost", "0.0.0.0:8080", "[::1]", "300.1.1.1", "eth0"] {
            let err = parse_address(
                AURCACHE_HTTP_LISTEN_ADDRESS,
                Some(value),
                DEFAULT_LISTEN_ADDRESS,
            )
            .unwrap_err();
            assert_eq!(
                err,
                InvalidListenSetting {
                    var: AURCACHE_HTTP_LISTEN_ADDRESS,
                    value: value.to_string(),
                }
            );
            let message = err.to_string();
            assert!(
                message.starts_with("AURCACHE_HTTP_LISTEN_ADDRESS is `"),
                "{message}"
            );
            assert!(message.contains("not an IP address"), "{message}");
        }
    }

    /// A value that is not a port means the default port, with a warning, so
    /// that a typo or a Kubernetes service link does not stop the server.
    #[test]
    fn a_value_that_is_not_a_port_is_the_default() {
        for value in [
            "0",
            "65536",
            "-1",
            "80a",
            "8081.0",
            ":8081",
            "http://host:8081",
            "tcp://10.43.0.12:8081",
            "tcp://aurcache-repo:8081",
            "udp://10.43.0.12:53",
            "sctp://[fd00::1]:9",
            "tcp://",
        ] {
            assert_eq!(
                parse_port(AURCACHE_REPO_PORT, Some(value), 8081),
                Err(IgnoredPort {
                    var: AURCACHE_REPO_PORT,
                    value: value.to_string(),
                    default: 8081,
                })
            );
        }
    }

    #[test]
    fn the_warning_names_the_variable_the_value_and_the_default() {
        let ignored = parse_port(AURCACHE_REPO_PORT, Some(" 80a "), 8081).unwrap_err();
        assert_eq!(
            ignored.to_string(),
            "AURCACHE_REPO_PORT is `80a`, which is not a port, so the server uses the default \
             port, 8081. To remove this warning, set AURCACHE_REPO_PORT to a port number from 1 \
             to 65535."
        );
    }

    #[test]
    fn the_warning_for_a_service_link_names_the_service_and_the_fix() {
        let ignored =
            parse_port(AURCACHE_WORKER_PORT, Some("tcp://10.43.0.12:8083"), 8083).unwrap_err();
        assert_eq!(
            ignored.to_string(),
            "AURCACHE_WORKER_PORT is `tcp://10.43.0.12:8083`, which is not a port, so the server \
             uses the default port, 8083. To remove this warning, set AURCACHE_WORKER_PORT to a \
             port number from 1 to 65535. Kubernetes sets this value for a Service named \
             `aurcache-worker`. To stop that, set `enableServiceLinks: false` in the pod spec. \
             See https://lukas-heiligenbrunner.github.io/AURCache/docs/Configuration/\
             environment-variables#kubernetes-service-links"
        );
    }
}

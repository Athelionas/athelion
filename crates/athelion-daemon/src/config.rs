//! Daemon configuration, read from a TOML file.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Directory for the daemon's database. Created with mode 0700.
    pub state_dir: PathBuf,
    /// Directory into which torrents are downloaded.
    pub download_dir: PathBuf,
    /// Further directories that a torrent may be saved or moved to through
    /// the API, including what is below them.
    #[serde(default)]
    pub allowed_dirs: Vec<PathBuf>,
    /// Where a download is kept until it is complete; it is then moved to
    /// the directory it was added for. Unset, it is downloaded in place.
    #[serde(default)]
    pub incomplete_dir: Option<PathBuf>,
    /// A directory whose `*.torrent` files are added as they appear.
    #[serde(default)]
    pub watch_dir: Option<PathBuf>,
    /// A program run whenever a download completes: its path, then its
    /// arguments. It can be set here alone, never through the API.
    #[serde(default)]
    pub on_complete: Vec<String>,
    /// Set the room for the files of a torrent apart on the disk when it
    /// starts, instead of letting the files grow as data arrives.
    #[serde(default)]
    pub reserve_space: bool,
    #[serde(default)]
    pub api: Api,
    #[serde(default)]
    pub peers: Peers,
    #[serde(default)]
    pub trackers: Trackers,
    #[serde(default)]
    pub dht: Dht,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Api {
    /// Address of the HTTP API. Without a certificate it speaks plain HTTP,
    /// so anything other than loopback should then sit behind a
    /// TLS-terminating reverse proxy.
    pub listen: SocketAddr,
    /// Certificate chain and private key in PEM format. With both set the
    /// API is served over HTTPS only.
    pub tls_certificate: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Mark the session cookie `Secure`. Enable when served over HTTPS.
    /// A trusted proxy that reports HTTPS has the same effect.
    pub secure_cookies: bool,
    /// With a certificate, tell browsers to use HTTPS alone for this host
    /// name for a year (`Strict-Transport-Security`). Off by default, as
    /// it holds for every port of the host name, not only this one.
    pub hsts: bool,
    /// Addresses of reverse proxies whose `X-Forwarded-For` and
    /// `X-Forwarded-Proto` headers are believed. Empty by default: the
    /// headers are then ignored, as any client could forge them.
    pub trusted_proxies: Vec<IpAddr>,
}

impl Default for Api {
    fn default() -> Self {
        Api { listen: ([127, 0, 0, 1], 8080).into(), tls_certificate: None, tls_key: None, secure_cookies: false, hsts: false, trusted_proxies: Vec::new() }
    }
}

/// See `athelion_core::session::Encryption`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    Allow,
    #[default]
    Prefer,
    Require,
    Handshake,
}

impl From<Encryption> for athelion_core::session::Encryption {
    fn from(mode: Encryption) -> Self {
        match mode {
            Encryption::Allow => Self::Allow,
            Encryption::Prefer => Self::Prefer,
            Encryption::Require => Self::Require,
            Encryption::Handshake => Self::Handshake,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Peers {
    /// Address on which other BitTorrent peers connect.
    pub listen: SocketAddr,
    /// A second address for them, with the same port: an IPv6 address
    /// beside an IPv4 one in `listen`, or the other way round.
    pub also_listen: Option<std::net::IpAddr>,
    /// Do not tell peers and trackers which client this is.
    #[serde(default)]
    pub anonymous: bool,
    /// The network interfaces local discovery uses, by name; empty for
    /// the one the default route goes through.
    #[serde(default)]
    pub local_discovery_interfaces: Vec<String>,
    /// Obfuscation of peer connections: `allow` accepts it, `prefer`
    /// also tries it first on outgoing connections, `require` refuses
    /// everything else, `handshake` is `prefer` with the handshake alone
    /// obfuscated where the peer agrees.
    pub encryption: Encryption,
    /// Speak uTP beside TCP, on the UDP port with the same number.
    pub utp: bool,
    /// Try uTP before TCP on outgoing connections, not after it.
    pub utp_first: bool,
    /// Meet peers over WebRTC as well, as browsers and other WebTorrent
    /// clients do: those that the WebSocket trackers of a torrent
    /// introduce.
    pub webrtc: bool,
    /// Peer connections for all torrents together.
    pub max_connections: usize,
    /// Also look for peers on the local network by multicast. Every host
    /// there can then see which torrents this one takes part in.
    pub local_discovery: bool,
    /// Ask the router of the local network (NAT-PMP, else UPnP) to pass the port on
    /// from its public address, instead of forwarding it by hand.
    pub port_mapping: bool,
    /// The router to ask, by NAT-PMP alone, where it is not the one the
    /// default route goes through: its address and port.
    #[serde(default)]
    pub port_mapping_gateway: Option<SocketAddr>,
}

impl Default for Peers {
    fn default() -> Self {
        Peers {
            listen: ([0, 0, 0, 0], 6881).into(),
            also_listen: None,
            anonymous: false,
            local_discovery_interfaces: Vec::new(),
            encryption: Encryption::default(),
            utp: true,
            utp_first: false,
            webrtc: false,
            max_connections: athelion_core::session::DEFAULT_MAX_CONNECTIONS,
            local_discovery: false,
            port_mapping: false,
            port_mapping_gateway: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Trackers {
    /// Permit trackers and peers on loopback, private and link-local
    /// addresses. Leave disabled unless the local network is needed.
    pub allow_private_addresses: bool,
    /// What is done about a tracker that keeps failing.
    pub failing: Failing,
    /// How many minutes after a tracker was moved a tier later it is
    /// first asked whether it works again; the wait doubles with each
    /// failure, up to `probe_longest_minutes`.
    pub probe_first_minutes: u32,
    pub probe_longest_minutes: u32,
    /// Ask the trackers of private torrents beside the one of their tier
    /// that answers, as those of other torrents are.
    pub probe_private: bool,
}

impl Default for Trackers {
    fn default() -> Self {
        Trackers { allow_private_addresses: false, failing: Failing::default(), probe_first_minutes: 5, probe_longest_minutes: 60, probe_private: false }
    }
}

impl Trackers {
    /// As the engine takes it. Waits of no minutes are taken as one.
    pub fn failing(&self) -> athelion_core::tracker::Failing {
        use athelion_core::tracker::Moves;
        let minutes = |minutes: u32| std::time::Duration::from_secs(u64::from(minutes.max(1)) * 60);
        let mut failing = athelion_core::tracker::Failing::default();
        failing.moves = match self.failing {
            Failing::Off => Moves::Off,
            Failing::Demote => Moves::Demote,
            Failing::Promote => Moves::Promote,
        };
        failing.probe_first = minutes(self.probe_first_minutes);
        failing.probe_longest = minutes(self.probe_longest_minutes.max(self.probe_first_minutes));
        failing.probe_private = self.probe_private;
        failing
    }
}

/// See `athelion_core::tracker::Moves`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Failing {
    Off,
    Demote,
    #[default]
    Promote,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Dht {
    /// Find peers through the distributed hash table. Needed for magnet
    /// links without trackers. Private torrents never use it.
    pub enabled: bool,
    /// Nodes used to join the network, as `host:port`.
    pub bootstrap: Vec<String>,
}

impl Default for Dht {
    fn default() -> Self {
        Dht { enabled: true, bootstrap: athelion_core::dht::Config::public_bootstrap().bootstrap }
    }
}

/// The settings of the network side that can also be changed through the
/// API. Stored in the database once they are, and from then on they go
/// before what the file says, until they are reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    pub encryption: Encryption,
    pub utp: bool,
    pub utp_first: bool,
    pub max_connections: usize,
    pub local_discovery: bool,
    pub port_mapping: bool,
    pub dht: bool,
    /// Absent in what an earlier version stored: off then.
    #[serde(default)]
    pub webrtc: bool,
    /// The port peers connect to, on the address the file names. Absent
    /// in what an earlier version stored: the file's port then.
    #[serde(default)]
    pub port: Option<u16>,
    /// What is done about trackers that keep failing, as under
    /// `[trackers]` in the file. Absent in what an earlier version
    /// stored: the file's then.
    #[serde(default)]
    pub failing: Option<Failing>,
    #[serde(default)]
    pub probe_first_minutes: Option<u32>,
    #[serde(default)]
    pub probe_longest_minutes: Option<u32>,
    #[serde(default)]
    pub probe_private: Option<bool>,
}

/// The longest wait before a moved tracker is asked again that can be
/// asked for through the API: a day.
pub const MAX_PROBE_MINUTES: u32 = 24 * 60;

/// The lowest port that can be asked for through the API: the service has
/// no privilege to listen below it.
pub const MIN_PORT: u16 = 1024;

/// The most connections that can be asked for through the API.
pub const MAX_CONNECTIONS: usize = 10_000;

impl Network {
    /// Why these settings cannot be used, if they cannot.
    pub fn refusal(&self) -> Option<&'static str> {
        let minutes = |minutes: Option<u32>| minutes.is_none_or(|minutes| (1..=MAX_PROBE_MINUTES).contains(&minutes));
        match self.max_connections {
            10..=MAX_CONNECTIONS if !minutes(self.probe_first_minutes) || !minutes(self.probe_longest_minutes) => {
                Some("probe_first_minutes and probe_longest_minutes must be between 1 and 1440")
            }
            10..=MAX_CONNECTIONS if self.probe_first_minutes.zip(self.probe_longest_minutes).is_some_and(|(first, longest)| longest < first) => {
                Some("probe_longest_minutes must not be less than probe_first_minutes")
            }
            10..=MAX_CONNECTIONS => None,
            _ => Some("max_connections must be between 10 and 10000"),
        }
    }

    /// These settings with what they leave open taken from `other`: what
    /// an earlier version stored or sent does not have all of them.
    pub fn over(self, other: Network) -> Network {
        Network {
            port: self.port.or(other.port),
            failing: self.failing.or(other.failing),
            probe_first_minutes: self.probe_first_minutes.or(other.probe_first_minutes),
            probe_longest_minutes: self.probe_longest_minutes.or(other.probe_longest_minutes),
            probe_private: self.probe_private.or(other.probe_private),
            ..self
        }
    }
}

impl Config {
    /// The network settings as they stand in this configuration.
    pub fn network(&self) -> Network {
        Network {
            encryption: self.peers.encryption,
            utp: self.peers.utp,
            utp_first: self.peers.utp_first,
            max_connections: self.peers.max_connections,
            local_discovery: self.peers.local_discovery,
            port_mapping: self.peers.port_mapping,
            dht: self.dht.enabled,
            webrtc: self.peers.webrtc,
            port: Some(self.peers.listen.port()),
            failing: Some(self.trackers.failing),
            probe_first_minutes: Some(self.trackers.probe_first_minutes),
            probe_longest_minutes: Some(self.trackers.probe_longest_minutes),
            probe_private: Some(self.trackers.probe_private),
        }
    }

    /// Puts network settings in the place of this configuration's.
    pub fn set_network(&mut self, network: Network) {
        self.peers.encryption = network.encryption;
        self.peers.utp = network.utp;
        self.peers.utp_first = network.utp_first;
        self.peers.max_connections = network.max_connections;
        self.peers.local_discovery = network.local_discovery;
        self.peers.port_mapping = network.port_mapping;
        self.dht.enabled = network.dht;
        self.peers.webrtc = network.webrtc;
        if let Some(port) = network.port {
            self.peers.listen.set_port(port);
        }
        let trackers = &mut self.trackers;
        trackers.failing = network.failing.unwrap_or(trackers.failing);
        trackers.probe_first_minutes = network.probe_first_minutes.unwrap_or(trackers.probe_first_minutes);
        trackers.probe_longest_minutes = network.probe_longest_minutes.unwrap_or(trackers.probe_longest_minutes);
        trackers.probe_private = network.probe_private.unwrap_or(trackers.probe_private);
    }

    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Ok(toml::from_str(&text).map_err(|e| format!("invalid configuration in {}: {e}", path.display()))?)
    }

    /// A configuration from its text.
    pub fn load_str(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_secure_defaults() {
        let config: Config = toml::from_str("state_dir = '/var/lib/athelion'\ndownload_dir = '/srv/torrents'").unwrap();
        assert!(config.api.listen.ip().is_loopback());
        assert!(!config.trackers.allow_private_addresses);
        assert_eq!(config.peers.listen.port(), 6881);
        assert_eq!(config.peers.also_listen, None);
        let two: Config = toml::from_str("state_dir = '/a'\ndownload_dir = '/b'\n[peers]\nlisten = '192.0.2.10:6881'\nalso_listen = '2001:db8::10'").unwrap();
        assert_eq!(two.peers.also_listen, Some("2001:db8::10".parse().unwrap()));
        assert!(two.peers.local_discovery_interfaces.is_empty());
        let named: Config = toml::from_str("state_dir = '/a'\ndownload_dir = '/b'\n[peers]\nlocal_discovery_interfaces = ['lan0']").unwrap();
        assert_eq!(named.peers.local_discovery_interfaces, ["lan0"]);
        assert!(config.dht.enabled && !config.dht.bootstrap.is_empty());

        let text = "state_dir = '/a'\ndownload_dir = '/b'\n[dht]\nenabled = false";
        assert!(!toml::from_str::<Config>(text).unwrap().dht.enabled);
    }

    #[test]
    fn says_what_is_done_about_failing_trackers() {
        use athelion_core::tracker::Moves;
        use std::time::Duration;
        let parse = |trackers: &str| {
            toml::from_str::<Config>(&format!("state_dir = '/a'\ndownload_dir = '/b'\n[trackers]\n{trackers}")).map(|config| config.trackers.failing())
        };
        let default = parse("").unwrap();
        assert_eq!((default.moves, default.probe_private), (Moves::Promote, false));
        assert_eq!((default.probe_first, default.probe_longest), (Duration::from_secs(300), Duration::from_secs(3600)));
        assert_eq!(parse("failing = 'demote'").unwrap().moves, Moves::Demote);
        assert_eq!(parse("failing = 'off'").unwrap().moves, Moves::Off);
        let set = parse("probe_first_minutes = 10\nprobe_longest_minutes = 120\nprobe_private = true").unwrap();
        assert_eq!((set.probe_first, set.probe_longest, set.probe_private), (Duration::from_secs(600), Duration::from_secs(7200), true));
        // No wait of nothing, and the longest is no shorter than the first.
        let odd = parse("probe_first_minutes = 0\nprobe_longest_minutes = 0").unwrap();
        assert_eq!((odd.probe_first, odd.probe_longest), (Duration::from_secs(60), Duration::from_secs(60)));
        let odd = parse("probe_first_minutes = 30\nprobe_longest_minutes = 10").unwrap();
        assert_eq!((odd.probe_first, odd.probe_longest), (Duration::from_secs(1800), Duration::from_secs(1800)));
        assert!(parse("failing = 'sometimes'").is_err());
    }

    /// Network settings stored before the trackers' were among them leave
    /// those as the file has them.
    #[test]
    fn takes_from_the_file_what_stored_settings_leave_open() {
        let text = "state_dir = '/a'\ndownload_dir = '/b'\n[trackers]\nfailing = 'demote'\nprobe_first_minutes = 7\nprobe_private = true";
        let mut config: Config = toml::from_str(text).unwrap();
        let file = config.network();
        assert_eq!(
            (file.failing, file.probe_first_minutes, file.probe_longest_minutes, file.probe_private),
            (Some(Failing::Demote), Some(7), Some(60), Some(true))
        );
        let stored = r#"{"encryption":"require","utp":true,"utp_first":false,"max_connections":300,"local_discovery":false,"port_mapping":false,"dht":true,"webrtc":true,"port":6999}"#;
        let stored: Network = serde_json::from_str(stored).unwrap();
        assert_eq!((stored.failing, stored.probe_private), (None, None));
        let shown = stored.over(file);
        assert_eq!(
            (shown.failing, shown.probe_first_minutes, shown.probe_private, shown.webrtc, shown.port),
            (Some(Failing::Demote), Some(7), Some(true), true, Some(6999))
        );
        config.set_network(stored);
        assert_eq!(config.network(), shown);
        assert!(config.trackers.failing().probe_private);
        // What is chosen goes before the file.
        let chosen = Network { failing: Some(Failing::Off), probe_private: Some(false), probe_longest_minutes: Some(90), ..shown };
        config.set_network(chosen);
        assert_eq!(config.network(), chosen);
        assert_eq!(chosen.refusal(), None);
        assert!(Network { probe_first_minutes: Some(0), ..chosen }.refusal().is_some());
        assert!(Network { probe_longest_minutes: Some(MAX_PROBE_MINUTES + 1), ..chosen }.refusal().is_some());
        assert!(Network { probe_first_minutes: Some(91), ..chosen }.refusal().is_some());
        assert_eq!(Network { probe_first_minutes: None, probe_longest_minutes: None, ..chosen }.refusal(), None);
    }

    #[test]
    fn rejects_unknown_keys() {
        let text = "state_dir = '/a'\ndownload_dir = '/b'\n[api]\nlistn = '0.0.0.0:80'";
        assert!(toml::from_str::<Config>(text).is_err());
    }
}

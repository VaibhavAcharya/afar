use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use crate::protocol::TOKEN_LEN;
use crate::tls::FINGERPRINT_LEN;

const PREFIX: &str = "AFAR CONNECT";
const UNKNOWN_IP: &str = "-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub addresses: Vec<SocketAddr>,
    pub fingerprint: [u8; FINGERPRINT_LEN],
    pub token: [u8; TOKEN_LEN],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertisement {
    pub ip: Option<IpAddr>,
    pub port: u16,
    pub fingerprint: [u8; FINGERPRINT_LEN],
    pub token: [u8; TOKEN_LEN],
}

impl Advertisement {
    pub fn to_line(&self) -> String {
        let ip = self
            .ip
            .map_or_else(|| UNKNOWN_IP.to_string(), |ip| ip.to_string());
        format!(
            "{PREFIX} {ip} {} {} {}",
            self.port,
            hex::encode(self.fingerprint),
            hex::encode(self.token)
        )
    }

    pub fn parse(output: &str) -> Result<Self> {
        let line = output
            .lines()
            .find_map(|line| line.trim().strip_prefix(PREFIX))
            .ok_or_else(|| anyhow!("the server did not print a \"{PREFIX}\" line"))?;
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [ip, port, fingerprint, token] = fields.as_slice() else {
            bail!(
                "the \"{PREFIX}\" line has {} fields, expected 4",
                fields.len()
            );
        };
        let ip = match *ip {
            UNKNOWN_IP => None,
            ip => Some(ip.parse().context("invalid server IP address")?),
        };
        Ok(Self {
            ip,
            port: port.parse().context("invalid server port")?,
            fingerprint: decode_hex(fingerprint).context("invalid certificate fingerprint")?,
            token: decode_hex(token).context("invalid session token")?,
        })
    }

    pub fn into_session(self, host: &str) -> Result<SessionInfo> {
        let advertised = self.ip.map(|ip| SocketAddr::new(ip, self.port));
        let wants_ipv6 = advertised.is_some_and(|address| address.is_ipv6());
        let resolved: Vec<SocketAddr> = (host, self.port)
            .to_socket_addrs()
            .map(|found| {
                found
                    .filter(|address| address.is_ipv6() == wants_ipv6)
                    .collect()
            })
            .unwrap_or_default();

        let candidates: Vec<SocketAddr> = match advertised {
            Some(address) if is_public(address.ip()) => {
                std::iter::once(address).chain(resolved).collect()
            }
            _ => resolved.into_iter().chain(advertised).collect(),
        };
        let mut addresses = Vec::new();
        for address in candidates {
            if !addresses.contains(&address) {
                addresses.push(address);
            }
        }
        if addresses.is_empty() {
            bail!("cannot find an address for {host}");
        }
        Ok(SessionInfo {
            addresses,
            fingerprint: self.fingerprint,
            token: self.token,
        })
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            let carrier_grade_nat = first == 100 && second & 0xc0 == 64;
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || carrier_grade_nat)
        }
        IpAddr::V6(ip) => {
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local())
        }
    }
}

pub fn server_ip_from_ssh_connection(ssh_connection: &str) -> Option<IpAddr> {
    ssh_connection.split_whitespace().nth(2)?.parse().ok()
}

pub fn launch(destination: &str, ssh_command: &str, server_command: &str) -> Result<SessionInfo> {
    let mut ssh_words = ssh_command.split_whitespace();
    let program = ssh_words.next().context("the ssh command is empty")?;
    let ssh_args: Vec<&str> = ssh_words.collect();
    let output = Command::new(program)
        .args(&ssh_args)
        .arg(destination)
        .arg("--")
        .arg(server_command)
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} exited with {} while starting \"{server_command}\" on {destination}",
            output.status
        );
    }
    let host = configured_hostname(program, &ssh_args, destination).unwrap_or_else(|| {
        destination
            .rsplit('@')
            .next()
            .unwrap_or(destination)
            .to_string()
    });
    Advertisement::parse(&String::from_utf8_lossy(&output.stdout))?.into_session(&host)
}

fn configured_hostname(program: &str, ssh_args: &[&str], destination: &str) -> Option<String> {
    let output = Command::new(program)
        .args(ssh_args)
        .arg("-G")
        .arg(destination)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_configured_hostname(&String::from_utf8_lossy(&output.stdout))
}

fn parse_configured_hostname(ssh_config: &str) -> Option<String> {
    ssh_config
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|hostname| hostname.trim().to_string())
        .filter(|hostname| !hostname.is_empty())
}

fn decode_hex<const N: usize>(text: &str) -> Result<[u8; N]> {
    let bytes = hex::decode(text)?;
    bytes
        .try_into()
        .map_err(|bytes: Vec<u8>| anyhow!("expected {N} bytes, got {}", bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advertisement(ip: Option<IpAddr>) -> Advertisement {
        Advertisement {
            ip,
            port: 60001,
            fingerprint: [0xab; FINGERPRINT_LEN],
            token: [0xcd; TOKEN_LEN],
        }
    }

    #[test]
    fn line_round_trips_with_and_without_ip() {
        for ip in [
            None,
            Some("203.0.113.7".parse().unwrap()),
            Some("2001:db8::1".parse().unwrap()),
        ] {
            let original = advertisement(ip);
            assert_eq!(Advertisement::parse(&original.to_line()).unwrap(), original);
        }
    }

    #[test]
    fn finds_the_line_between_other_output() {
        let output = format!(
            "Welcome to the server\n{}\nmore noise\n",
            advertisement(None).to_line()
        );
        assert_eq!(Advertisement::parse(&output).unwrap(), advertisement(None));
    }

    #[test]
    fn rejects_missing_or_malformed_lines() {
        assert!(Advertisement::parse("command not found: afar").is_err());
        assert!(Advertisement::parse("AFAR CONNECT - 60001 abcd").is_err());
        assert!(Advertisement::parse("AFAR CONNECT - 60001 abcd ef01").is_err());
    }

    #[test]
    fn public_advertised_ip_is_tried_first() {
        let session = advertisement(Some("203.0.113.7".parse().unwrap()))
            .into_session("127.0.0.1")
            .unwrap();
        assert_eq!(
            session.addresses,
            [
                "203.0.113.7:60001".parse().unwrap(),
                "127.0.0.1:60001".parse().unwrap()
            ]
        );
    }

    #[test]
    fn private_advertised_ip_is_tried_after_the_ssh_host() {
        let session = advertisement(Some("10.0.0.5".parse().unwrap()))
            .into_session("127.0.0.1")
            .unwrap();
        assert_eq!(
            session.addresses,
            [
                "127.0.0.1:60001".parse().unwrap(),
                "10.0.0.5:60001".parse().unwrap()
            ]
        );
    }

    #[test]
    fn host_is_used_when_no_ip_is_advertised() {
        let session = advertisement(None).into_session("127.0.0.1").unwrap();
        assert_eq!(session.addresses, ["127.0.0.1:60001".parse().unwrap()]);
        assert!(advertisement(None).into_session("").is_err());
    }

    #[test]
    fn reads_hostname_from_ssh_config_output() {
        let config = "user deploy\nhostname build.example.com\nport 22\n";
        assert_eq!(
            parse_configured_hostname(config).as_deref(),
            Some("build.example.com")
        );
        assert_eq!(parse_configured_hostname("port 22\n"), None);
    }

    #[test]
    fn reads_server_ip_from_ssh_connection() {
        assert_eq!(
            server_ip_from_ssh_connection("198.51.100.4 51234 203.0.113.7 22"),
            Some("203.0.113.7".parse().unwrap())
        );
        assert_eq!(server_ip_from_ssh_connection(""), None);
    }
}

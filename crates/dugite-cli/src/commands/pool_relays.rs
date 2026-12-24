//! The relay options of `stake-pool registration-certificate`, read as cardano-cli reads them.
//!
//! cardano-cli's grammar (11.7 `Cardano/CLI/EraBased/Common/Option.hs` `pPoolRelay`) takes any
//! number of these, and the certificate has them in the order of the command line:
//!
//! - `[--pool-relay-ipv4 IP] [--pool-relay-ipv6 IP] --pool-relay-port PORT`, in any order and with
//!   at least one of the addresses
//! - `--single-host-pool-relay NAME`, then `--pool-relay-port PORT`
//! - `--multi-host-pool-relay NAME`
//!
//! An option that a relay has already begins the next relay.

use super::pool_args::{dns_name, ITS_PORT};
use anyhow::Result;
use clap::{ArgMatches, Args, Command, FromArgMatches};
use minicbor::Encoder;
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Args, Debug)]
struct RawPoolRelays {
    /// Pool relay: its IPv4 address, with the --pool-relay-port of the relay
    #[arg(long, value_name = "IP", value_parser = ipv4)]
    pool_relay_ipv4: Vec<Ipv4Addr>,
    /// Pool relay: its IPv6 address, alone or beside the IPv4 address of the same relay
    #[arg(long, value_name = "IP", value_parser = ipv6)]
    pool_relay_ipv6: Vec<Ipv6Addr>,
    /// Port of the relay whose address or --single-host-pool-relay stands beside it
    #[arg(long, value_name = "PORT", value_parser = port)]
    pool_relay_port: Vec<u16>,
    /// Pool relay: DNS name with an A or AAAA record, followed by its --pool-relay-port
    #[arg(long, value_name = "NAME", value_parser = dns_name)]
    single_host_pool_relay: Vec<String>,
    /// Pool relay: DNS name with an SRV record (e.g., "_cardano._tcp.example.com"), without a port
    #[arg(long, value_name = "NAME", value_parser = dns_name)]
    multi_host_pool_relay: Vec<String>,
}

fn ipv4(text: &str) -> Result<Ipv4Addr, String> {
    text.parse()
        .map_err(|_| format!("this is not an IPv4 address; {ITS_PORT}"))
}

fn ipv6(text: &str) -> Result<Ipv6Addr, String> {
    text.parse()
        .map_err(|_| format!("this is not an IPv6 address; {ITS_PORT}"))
}

/// cardano-cli writes 70000 as 4464. Such a port is refused here.
fn port(text: &str) -> Result<u16, String> {
    match text.parse() {
        Ok(port) if !text.starts_with('+') => Ok(port),
        _ => Err("this is not a port (0 to 65535)".into()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PoolRelay {
    /// With at least one address
    Address {
        port: u16,
        ipv4: Option<Ipv4Addr>,
        ipv6: Option<Ipv6Addr>,
    },
    SingleHost {
        port: u16,
        name: String,
    },
    MultiHost {
        name: String,
    },
}

impl PoolRelay {
    /// As in a pool registration certificate.
    pub(crate) fn to_cbor(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut enc = Encoder::new(&mut out);
        match self {
            Self::Address { port, ipv4, ipv6 } => {
                enc.array(4)?.u8(0)?.u16(*port)?;
                match ipv4 {
                    Some(address) => enc.bytes(&address.octets())?,
                    None => enc.null()?,
                };
                match ipv6 {
                    Some(address) => enc.bytes(&ledger_ipv6(address))?,
                    None => enc.null()?,
                };
            }
            Self::SingleHost { port, name } => {
                enc.array(3)?.u8(1)?.u16(*port)?.str(name)?;
            }
            Self::MultiHost { name } => {
                enc.array(2)?.u8(2)?.str(name)?;
            }
        }
        Ok(out)
    }
}

/// The ledger writes the address as four 32-bit words, each with its lowest byte first.
fn ledger_ipv6(address: &Ipv6Addr) -> [u8; 16] {
    let mut bytes = address.octets();
    for word in bytes.chunks_exact_mut(4) {
        word.reverse();
    }
    bytes
}

/// In the order of the command line
#[derive(Debug)]
pub(crate) struct PoolRelays(pub Vec<PoolRelay>);

impl Args for PoolRelays {
    fn augment_args(command: Command) -> Command {
        RawPoolRelays::augment_args(command)
    }

    fn augment_args_for_update(command: Command) -> Command {
        RawPoolRelays::augment_args_for_update(command)
    }
}

impl FromArgMatches for PoolRelays {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Self::from_arg_matches_mut(&mut matches.clone())
    }

    fn from_arg_matches_mut(matches: &mut ArgMatches) -> Result<Self, clap::Error> {
        let places =
            |id: &str| -> Vec<usize> { matches.indices_of(id).into_iter().flatten().collect() };
        let at = [
            places("pool_relay_ipv4"),
            places("pool_relay_ipv6"),
            places("pool_relay_port"),
            places("single_host_pool_relay"),
            places("multi_host_pool_relay"),
        ];
        let raw = RawPoolRelays::from_arg_matches_mut(matches)?;
        let options: [Vec<Given>; 5] = [
            raw.pool_relay_ipv4.into_iter().map(Given::Ipv4).collect(),
            raw.pool_relay_ipv6.into_iter().map(Given::Ipv6).collect(),
            raw.pool_relay_port.into_iter().map(Given::Port).collect(),
            raw.single_host_pool_relay
                .into_iter()
                .map(Given::SingleHost)
                .collect(),
            raw.multi_host_pool_relay
                .into_iter()
                .map(Given::MultiHost)
                .collect(),
        ];
        let mut placed: Vec<(usize, Given)> = at
            .into_iter()
            .zip(options)
            .flat_map(|(at, options)| at.into_iter().zip(options))
            .collect();
        placed.sort_by_key(|(place, _)| *place);
        group(placed.into_iter().map(|(_, given)| given))
            .map(Self)
            .map_err(|message| {
                clap::Error::raw(clap::error::ErrorKind::ValueValidation, message + "\n")
            })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// One option of the command line
#[derive(Debug)]
enum Given {
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
    Port(u16),
    SingleHost(String),
    MultiHost(String),
}

/// The options of a relay that is not complete, or can still get another one
#[derive(Debug, Default)]
struct Open {
    /// Of a --single-host-pool-relay: only its port can follow
    name: Option<String>,
    ipv4: Option<Ipv4Addr>,
    ipv6: Option<Ipv6Addr>,
    port: Option<u16>,
}

impl Open {
    /// Ends the relay, if there is one.
    fn close(&mut self) -> Result<Option<PoolRelay>, String> {
        match std::mem::take(self) {
            Self {
                name: Some(name), ..
            } => Err(format!(
                "--single-host-pool-relay {name}: its --pool-relay-port must follow it"
            )),
            Self {
                ipv4: None,
                ipv6: None,
                port,
                ..
            } => match port {
                None => Ok(None),
                Some(port) => Err(format!(
                    "--pool-relay-port {port} belongs to no relay: it stands beside a \
                     --pool-relay-ipv4 or --pool-relay-ipv6, or after a --single-host-pool-relay"
                )),
            },
            Self {
                ipv4,
                ipv6,
                port: Some(port),
                ..
            } => Ok(Some(PoolRelay::Address { port, ipv4, ipv6 })),
            Self { ipv4, ipv6, .. } => {
                let ipv4 = ipv4.map(|address| format!("--pool-relay-ipv4 {address}"));
                let ipv6 = ipv6.map(|address| format!("--pool-relay-ipv6 {address}"));
                let relay = ipv4.or(ipv6).unwrap_or_default();
                Err(format!("{relay} has no --pool-relay-port"))
            }
        }
    }
}

fn group(options: impl Iterator<Item = Given>) -> Result<Vec<PoolRelay>, String> {
    let mut relays = Vec::new();
    let mut open = Open::default();
    for given in options {
        // A relay ends where an option comes that it cannot take.
        let ends = match &given {
            Given::Port(_) => open.port.is_some(),
            Given::Ipv4(_) => open.name.is_some() || open.ipv4.is_some(),
            Given::Ipv6(_) => open.name.is_some() || open.ipv6.is_some(),
            Given::SingleHost(_) | Given::MultiHost(_) => true,
        };
        if ends {
            relays.extend(open.close()?);
        }
        match given {
            Given::Ipv4(address) => open.ipv4 = Some(address),
            Given::Ipv6(address) => open.ipv6 = Some(address),
            Given::Port(port) => match open.name.take() {
                Some(name) => relays.push(PoolRelay::SingleHost { port, name }),
                None => open.port = Some(port),
            },
            Given::SingleHost(name) => open.name = Some(name),
            Given::MultiHost(name) => relays.push(PoolRelay::MultiHost { name }),
        }
    }
    relays.extend(open.close()?);
    Ok(relays)
}

#[cfg(test)]
mod tests {
    use super::super::transaction::write_var_len_list;
    use super::*;
    use clap::Parser;
    use std::collections::HashMap;

    #[derive(Parser, Debug)]
    struct Cli {
        #[command(flatten)]
        relays: PoolRelays,
        #[arg(long = "pledge")]
        _pledge: Option<u64>,
    }

    fn parse(line: &str) -> Result<Vec<PoolRelay>, String> {
        let words = ["test"].into_iter().chain(line.split_whitespace());
        let cli = Cli::try_parse_from(words).map_err(|error| error.to_string())?;
        Ok(cli.relays.0)
    }

    /// `fixtures/pool_relays/gen.py`: the option at place N has a value with N in it.
    fn command_line(sequence: &str) -> String {
        let option = |(at, letter): (usize, char)| {
            let place = at + 1;
            match letter {
                '4' => format!("--pool-relay-ipv4 1.2.3.{place}"),
                '6' => format!("--pool-relay-ipv6 2001:db8::{place}"),
                'p' => format!("--pool-relay-port {place}"),
                's' => format!("--single-host-pool-relay s{place}"),
                'm' => format!("--multi-host-pool-relay m{place}"),
                _ => panic!("{sequence}"),
            }
        };
        let options: Vec<String> = sequence.chars().enumerate().map(option).collect();
        options.join(" ")
    }

    /// Every sequence of up to four options gives the relays of cardano-cli, byte for byte, or
    /// is refused as there.
    #[test]
    fn the_relays_are_those_of_cardano_cli() {
        let recorded: HashMap<&str, &str> =
            include_str!("../../tests/fixtures/pool_relays/cardano-cli-11.7.txt")
                .lines()
                .map(|line| line.split_once(' ').unwrap())
                .collect();
        let mut sequences = vec![String::new()];
        let mut taken = 0;
        for _ in 0..4 {
            sequences = sequences
                .iter()
                .flat_map(|start| "46psm".chars().map(move |next| format!("{start}{next}")))
                .collect();
            for sequence in &sequences {
                let relays = parse(&command_line(sequence)).ok().map(|relays| {
                    let relays: Vec<_> = relays.iter().map(|r| r.to_cbor().unwrap()).collect();
                    let mut out = Vec::new();
                    write_var_len_list(&mut out, &relays);
                    hex::encode(out)
                });
                let expected = recorded.get(sequence.as_str());
                assert_eq!(relays.as_deref(), expected.copied(), "{sequence}");
                taken += usize::from(relays.is_some());
            }
        }
        assert_eq!(taken, recorded.len());
        assert_eq!(taken, TAKEN);
    }

    const TAKEN: usize = 73;

    #[test]
    fn other_options_may_stand_between_those_of_a_relay() {
        let relays = "--pool-relay-port=1 --pledge 5 --pool-relay-ipv4=1.2.3.4";
        let expected = PoolRelay::Address {
            port: 1,
            ipv4: Some(Ipv4Addr::new(1, 2, 3, 4)),
            ipv6: None,
        };
        assert_eq!(parse(relays), Ok(vec![expected]));
        assert_eq!(parse("--pledge 5"), Ok(vec![]));
    }

    #[test]
    fn an_address_and_a_port_are_exact() {
        assert_eq!(ipv4("1.2.3.4"), Ok(Ipv4Addr::new(1, 2, 3, 4)));
        for text in [
            "10.0.0.256",
            "010.0.0.1",
            "1.2.3",
            "1.2.3.4.5",
            "1.2.3.4:3001",
            " 1.2.3.4",
            "::1",
            "",
        ] {
            assert!(ipv4(text).is_err(), "{text:?}");
        }
        assert_eq!(ipv6("::1"), Ok(Ipv6Addr::LOCALHOST));
        assert!(ipv6("::ffff:1.2.3.4").is_ok());
        for text in [
            "1::2::3",
            "[::1]:3001",
            "[::1]",
            "fe80::1%en0",
            "1.2.3.4",
            "",
        ] {
            assert!(ipv6(text).is_err(), "{text:?}");
        }
        assert_eq!((port("0"), port("65535")), (Ok(0), Ok(65535)));
        for text in ["65536", "70000", "-1", "+1", " 1", "60001x", "x", ""] {
            assert!(port(text).is_err(), "{text:?}");
        }
    }

    /// The form of v2.8.0, `HOST:PORT` in one value, is an error that names the new option.
    #[test]
    fn a_port_in_the_value_is_refused_with_the_name_of_its_option() {
        for line in [
            "--pool-relay-ipv4 1.2.3.4:3001",
            "--single-host-pool-relay relay.example.com:3001",
            // The value left as it was, with the new option after it
            "--pool-relay-ipv4 1.2.3.4:3001 --pool-relay-port 3001",
            "--single-host-pool-relay relay.example.com:3001 --pool-relay-port 3001",
            "--multi-host-pool-relay relay.example.com:3001",
        ] {
            let message = parse(line).unwrap_err();
            assert!(message.contains(ITS_PORT), "{message}");
        }
    }
}

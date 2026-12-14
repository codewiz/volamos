//! The host's local network databases (`services` and `protocols`), read
//! for `bsdsocket.library`'s `getservent()` and `getprotoent()` families.
//!
//! The lookups by name and number (`getservbyname`, `getprotobynumber`, ...)
//! ask the host's C library, which keeps its own position in these files; an
//! iteration that shared it would be moved by any lookup made in the middle
//! of it, and the guest's `setservent()`/`endservent()` would have to reach
//! into the host's process-global state. So the iterators read the files
//! themselves, once, into a list the guest steps through with a cursor of
//! its own (see [`crate::bsdsocket`]).
//!
//! The format is the BSD one, which is also what AmiTCP's `DEVS:Internet/
//! services` and `protocols` use: one entry a line, `name port/proto
//! [alias ...]` or `name number [alias ...]`, anything after a `#` a comment,
//! blank lines and lines that are no entry skipped. The same name on a TCP and
//! a UDP line is two entries, in file order.
//!
//! The files are in `/etc` on Unix hosts and under
//! `%SystemRoot%\System32\drivers\etc` on Windows. A file that can't be read
//! is an empty database, as on a stack with an empty `DEVS:Internet/services`.

use std::path::PathBuf;

/// One line of a `services` database: `name port/proto [alias ...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceEntry {
    pub name: String,
    pub aliases: Vec<String>,
    /// The port number in plain (host) order.
    pub port: u16,
    pub proto: String,
}

/// One line of a `protocols` database: `name number [alias ...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolEntry {
    pub name: String,
    pub aliases: Vec<String>,
    pub number: i32,
}

/// `text` as a number if it is only digits: `str::parse` would also take a
/// leading `+` (`+80/tcp` is no port).
fn digits<T: std::str::FromStr>(text: &str) -> Option<T> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// The words of `line` before any `#` comment.
fn words(line: &str) -> Vec<&str> {
    line.split('#')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect()
}

/// The entries of a `services` database in `text`, in order. A line with no
/// `port/proto` second word, a port that isn't a number up to 65535, or an
/// empty protocol is skipped.
pub fn parse_services(text: &str) -> Vec<ServiceEntry> {
    text.lines()
        .filter_map(|line| {
            let words = words(line);
            let (name, port_proto) = (words.first()?, words.get(1)?);
            let (port, proto) = port_proto.split_once('/')?;
            if proto.is_empty() {
                return None;
            }
            Some(ServiceEntry {
                name: (*name).to_string(),
                aliases: words[2..].iter().map(|s| (*s).to_string()).collect(),
                port: digits(port)?,
                proto: proto.to_string(),
            })
        })
        .collect()
}

/// The entries of a `protocols` database in `text`, in order. A line with no
/// numeric second word is skipped.
pub fn parse_protocols(text: &str) -> Vec<ProtocolEntry> {
    text.lines()
        .filter_map(|line| {
            let words = words(line);
            let (name, number) = (words.first()?, words.get(1)?);
            Some(ProtocolEntry {
                name: (*name).to_string(),
                aliases: words[2..].iter().map(|s| (*s).to_string()).collect(),
                number: digits(number)?,
            })
        })
        .collect()
}

/// Where the host keeps the database file called `name`.
fn host_path(name: &str) -> PathBuf {
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        PathBuf::from(root)
            .join("System32")
            .join("drivers")
            .join("etc")
            .join(name)
    } else {
        PathBuf::from("/etc").join(name)
    }
}

/// The text of the host's database file `name`, empty if it can't be read.
fn read_host_file(name: &str) -> String {
    std::fs::read(host_path(name))
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// The host's `services` database.
pub fn read_services() -> Vec<ServiceEntry> {
    parse_services(&read_host_file("services"))
}

/// The host's `protocols` database.
pub fn read_protocols() -> Vec<ProtocolEntry> {
    parse_protocols(&read_host_file("protocols"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_have_a_port_a_protocol_and_aliases() {
        let text = "\
# a comment
echo            7/tcp
echo            7/udp
http            80/tcp          www www-http   # World Wide Web
\tdomain\t53/udp\t
";
        let got = parse_services(text);
        assert_eq!(got.len(), 4, "the same name on tcp and udp is two entries");
        assert_eq!(
            got[0],
            ServiceEntry {
                name: "echo".into(),
                aliases: vec![],
                port: 7,
                proto: "tcp".into()
            }
        );
        assert_eq!(got[1].proto, "udp");
        assert_eq!(
            got[2].aliases,
            ["www", "www-http"],
            "the comment is not an alias"
        );
        assert_eq!((got[3].name.as_str(), got[3].port), ("domain", 53));
    }

    #[test]
    fn service_lines_that_are_no_entry_are_skipped() {
        let text = "\
justaname
noslash 80
noproto 80/
bigport 65536/tcp
negative -1/tcp
word  eighty/tcp
plus +80/tcp
   # only a comment
ok 1/tcp
";
        let got = parse_services(text);
        assert_eq!(
            got.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["ok"]
        );
        assert_eq!(parse_services("65535/tcp x\nx 65535/tcp")[0].port, 65535);
        assert!(parse_services("").is_empty());
    }

    #[test]
    fn protocols_have_a_number_and_aliases() {
        let text = "\
ip      0       IP      # internet protocol, pseudo protocol number
icmp    1       ICMP
tcp     6       TCP
bad     six
";
        let got = parse_protocols(text);
        assert_eq!(
            got,
            [
                ProtocolEntry {
                    name: "ip".into(),
                    aliases: vec!["IP".into()],
                    number: 0
                },
                ProtocolEntry {
                    name: "icmp".into(),
                    aliases: vec!["ICMP".into()],
                    number: 1
                },
                ProtocolEntry {
                    name: "tcp".into(),
                    aliases: vec!["TCP".into()],
                    number: 6
                },
            ]
        );
    }

    #[test]
    fn a_missing_file_is_an_empty_database() {
        assert!(parse_services(&read_host_file("no-such-database")).is_empty());
        assert!(parse_protocols(&read_host_file("no-such-database")).is_empty());
    }
}

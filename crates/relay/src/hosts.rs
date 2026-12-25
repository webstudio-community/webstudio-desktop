//! Maps the addresses the builder sees on this computer to the instance's.
//!
//! The builder reads the project id from its own host name (`p-<id>.<host>`),
//! so each instance host has a `localhost` twin rather than a path prefix.

use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::{Captures, Regex};
use url::Url;

const UUID: &str = "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}";

static ORIGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(https?)://([A-Za-z0-9.-]+(?::\d+)?)").unwrap());
static PROJECT_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^p-({UUID})(?:-dot-(.+))?$")).unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    pub scheme: String,
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalHost {
    Dashboard,
    Builder { project_id: String },
}

impl Instance {
    /// Accepts what a person types: `studio.example.com` or a full URL.
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        let input = if input.contains("://") {
            input.to_owned()
        } else {
            format!("https://{input}")
        };
        let url = Url::parse(&input).context("invalid address")?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("the address must start with https://");
        }
        let host = url.host_str().context("the address has no host")?;
        let host = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        Ok(Self {
            scheme: url.scheme().to_owned(),
            host,
        })
    }

    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.host)
    }

    /// Mirrors `builderUrl` in the builder, including its `-dot-` form for
    /// hosts of more than three labels.
    pub fn upstream_host(&self, local: &LocalHost) -> String {
        let LocalHost::Builder { project_id } = local else {
            return self.host.clone();
        };
        let mut labels = self.host.split('.');
        if self.host.split('.').count() <= 3 {
            return format!("p-{project_id}.{}", self.host);
        }
        let first = labels.next().unwrap_or_default();
        let rest = labels.collect::<Vec<_>>().join(".");
        format!("p-{project_id}-dot-{first}.{rest}")
    }

    pub fn upstream_origin(&self, local: &LocalHost) -> String {
        format!("{}://{}", self.scheme, self.upstream_host(local))
    }

    fn local_from_upstream(&self, host: &str) -> Option<LocalHost> {
        if host == self.host {
            return Some(LocalHost::Dashboard);
        }
        let (label, rest) = host.split_once('.').unwrap_or((host, ""));
        let project_id = PROJECT_LABEL.captures(label)?.get(1)?.as_str().to_owned();
        let local = LocalHost::Builder { project_id };
        let expected = self.upstream_host(&local);
        (!rest.is_empty() && expected.eq_ignore_ascii_case(host)).then_some(local)
    }

    /// Replaces every instance origin in `text` by its local twin.
    pub fn localize(&self, text: &str, port: u16) -> String {
        ORIGIN
            .replace_all(text, |captures: &Captures| {
                match self.local_from_upstream(&captures[2]) {
                    Some(local) => local_origin(&local, port),
                    None => captures[0].to_owned(),
                }
            })
            .into_owned()
    }

    /// The local twin of an instance URL, or `None` for any other site.
    pub fn localize_url(&self, url: &str, port: u16) -> Option<String> {
        let captures = ORIGIN.captures(url)?;
        let matched = captures.get(0)?;
        if matched.start() != 0 {
            return None;
        }
        let local = self.local_from_upstream(&captures[2])?;
        Some(format!(
            "{}{}",
            local_origin(&local, port),
            &url[matched.end()..]
        ))
    }

    /// Replaces a local origin (`Origin`, `Referer`) by the instance's.
    pub fn delocalize(&self, url: &str, port: u16) -> String {
        ORIGIN
            .replace(url, |captures: &Captures| {
                match parse_local_host(&captures[2], port) {
                    Some(local) => self.upstream_origin(&local),
                    None => captures[0].to_owned(),
                }
            })
            .into_owned()
    }
}

/// Any other host is refused: it would be a DNS rebinding attempt.
pub fn parse_local_host(host: &str, port: u16) -> Option<LocalHost> {
    let name = host.strip_suffix(&format!(":{port}"))?;
    if name == "localhost" {
        return Some(LocalHost::Dashboard);
    }
    let label = name.strip_suffix(".localhost")?;
    let captures = PROJECT_LABEL.captures(label)?;
    if captures.get(2).is_some() {
        return None;
    }
    Some(LocalHost::Builder {
        project_id: captures[1].to_owned(),
    })
}

pub fn local_origin(local: &LocalHost, port: u16) -> String {
    match local {
        LocalHost::Dashboard => format!("http://localhost:{port}"),
        LocalHost::Builder { project_id } => format!("http://p-{project_id}.localhost:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4b787b02-665c-4203-9609-9b14631d01ba";

    fn builder() -> LocalHost {
        LocalHost::Builder {
            project_id: ID.into(),
        }
    }

    #[test]
    fn parses_typed_addresses() {
        assert_eq!(
            Instance::parse(" studio.example.com/dashboard ")
                .unwrap()
                .origin(),
            "https://studio.example.com"
        );
        assert_eq!(
            Instance::parse("http://localhost:3000").unwrap().origin(),
            "http://localhost:3000"
        );
        assert!(Instance::parse("ftp://example.com").is_err());
        assert!(Instance::parse("").is_err());
    }

    #[test]
    fn maps_builder_hosts_both_ways() {
        for (address, expected) in [
            ("studio.example.com", format!("p-{ID}.studio.example.com")),
            ("a.b.example.com", format!("p-{ID}-dot-a.b.example.com")),
            ("http://localhost:3000", format!("p-{ID}.localhost:3000")),
        ] {
            let instance = Instance::parse(address).unwrap();
            assert_eq!(instance.upstream_host(&builder()), expected);
            assert_eq!(instance.local_from_upstream(&expected), Some(builder()));
        }
    }

    #[test]
    fn localizes_only_the_instance() {
        let instance = Instance::parse("studio.example.com").unwrap();
        let text = format!(
            "frame-src https://p-{ID}.studio.example.com/canvas https://help.webstudio.is/ https://evil-studio.example.com"
        );
        assert_eq!(
            instance.localize(&text, 47821),
            format!(
                "frame-src http://p-{ID}.localhost:47821/canvas https://help.webstudio.is/ https://evil-studio.example.com"
            )
        );
        assert_eq!(instance.localize_url("https://github.com/login", 1), None);
        assert_eq!(
            instance.localize_url("https://studio.example.com/a?b=https://x.y", 1),
            Some("http://localhost:1/a?b=https://x.y".into())
        );
    }

    #[test]
    fn delocalizes_request_origins() {
        let instance = Instance::parse("studio.example.com").unwrap();
        assert_eq!(
            instance.delocalize(&format!("http://p-{ID}.localhost:47821/x"), 47821),
            format!("https://p-{ID}.studio.example.com/x")
        );
    }

    #[test]
    fn refuses_foreign_hosts() {
        assert_eq!(
            parse_local_host("localhost:1", 1),
            Some(LocalHost::Dashboard)
        );
        assert_eq!(
            parse_local_host(&format!("p-{ID}.localhost:1"), 1),
            Some(builder())
        );
        for host in [
            "evil.com:1",
            "localhost:2",
            "localhost",
            "x.localhost:1",
            "127.0.0.1:1",
        ] {
            assert_eq!(parse_local_host(host, 1), None, "{host}");
        }
    }
}

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use ureq::http::Uri;
use ureq::http::uri::Authority;

use crate::alert::Alert;
use crate::config::{Config, DISCORD_HOSTS, NtfyConfig, NtfyDelivery, Priority, Render};

const DISCORD_WEBHOOK_PATH: &str = "/api/webhooks/";

/// A message another program composed: a health reporter's transition or
/// digest. Delivered through the same sinks and the same secret handling as
/// an agent alert, so the topic is still read only here and never echoed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Message {
    pub title: String,
    pub message: String,
    #[serde(default = "default_priority", deserialize_with = "priority_field")]
    pub priority: Priority,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub click: Option<String>,
}

fn default_priority() -> Priority {
    Priority::DEFAULT
}

fn priority_field<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Priority, D::Error> {
    let v = <i64 as serde::Deserialize>::deserialize(d)?;
    Priority::try_from(v)
        .map_err(|v| serde::de::Error::custom(format!("priority {v} is outside 1..=5")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub url: String,
    pub content_type: &'static str,
    pub body: String,
    pub proxy: Option<String>,
}

/// Why a sink could not deliver. Never carries a secret's contents.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SinkError {
    #[error("secret file {0} is missing")]
    Missing(PathBuf),
    #[error("secret file {0} is unreadable: {1}")]
    Unreadable(PathBuf, String),
    #[error("secret file {0} is empty")]
    Empty(PathBuf),
    #[error("secret file {0} does not hold {1}")]
    Malformed(PathBuf, &'static str),
    #[error("secret file {0} names a webhook that webhook_hosts does not allow")]
    HostRefused(PathBuf),
    #[error("{0} is not an http(s) URL")]
    BadServer(String),
    #[error("delivery failed: {0}")]
    Transport(String),
    #[error("server answered HTTP {0}")]
    Status(u16),
}

pub trait Transport {
    /// # Errors
    ///
    /// Returns the transport failure; an HTTP status is a success at this layer.
    fn send(&self, request: &HttpRequest) -> Result<u16, String>;

    fn pause(&self, length: Duration) {
        std::thread::sleep(length);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Configured,
    DirectFallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub status: u16,
    pub route: Route,
    pub tries: u32,
}

impl std::fmt::Display for Sent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.status)?;
        if self.tries > 1 {
            write!(f, ", try {}", self.tries)?;
        }
        if self.route == Route::DirectFallback {
            write!(f, ", direct after the proxy failed")?;
        }
        Ok(())
    }
}

pub struct Ureq {
    agent: ureq::Agent,
    timeout: Duration,
}

impl Ureq {
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            agent: Self::config(timeout).build().into(),
            timeout,
        }
    }

    fn config(timeout: Duration) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
        ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .ip_family(ureq::config::IpFamily::Ipv4Only)
    }

    fn agent_for(&self, request: &HttpRequest) -> Result<ureq::Agent, String> {
        let Some(proxy) = &request.proxy else {
            return Ok(self.agent.clone());
        };
        let proxy = ureq::Proxy::new(proxy).map_err(|e| format!("proxy {proxy}: {e}"))?;
        Ok(Self::config(self.timeout).proxy(Some(proxy)).build().into())
    }
}

impl Transport for Ureq {
    fn send(&self, request: &HttpRequest) -> Result<u16, String> {
        self.agent_for(request)?
            .post(&request.url)
            .header("Content-Type", request.content_type)
            .send(request.body.as_str())
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string())
    }
}

pub trait Sink {
    fn name(&self) -> String;

    /// # Errors
    ///
    /// Returns why this sink cannot deliver right now.
    fn request(&self, alert: &Alert) -> Result<HttpRequest, SinkError>;

    /// # Errors
    ///
    /// Returns why this sink cannot deliver right now.
    fn message_request(&self, message: &Message) -> Result<HttpRequest, SinkError>;

    fn delivery(&self) -> NtfyDelivery {
        NtfyDelivery::default()
    }
}

fn read_secret(path: &Path) -> Result<String, SinkError> {
    let text = std::fs::read_to_string(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => SinkError::Missing(path.to_path_buf()),
        _ => SinkError::Unreadable(path.to_path_buf(), e.kind().to_string()),
    })?;
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(SinkError::Empty(path.to_path_buf()));
    }
    Ok(text)
}

pub struct Discord {
    pub webhook_url_file: PathBuf,
    pub mention: String,
    pub hosts: Vec<String>,
    pub render: Render,
}

impl Sink for Discord {
    fn name(&self) -> String {
        "discord".into()
    }

    fn request(&self, alert: &Alert) -> Result<HttpRequest, SinkError> {
        let url = self.webhook_url()?;
        let r = &self.render;
        let mut content = if alert.context.is_some() {
            format!("**{}**\n{}", alert.title(r), alert.body(r))
        } else {
            format!("**{}** — {}", alert.headline(r), alert.line(r))
        };
        if !self.mention.is_empty() {
            content = format!("{} {content}", self.mention);
        }
        Ok(HttpRequest {
            url,
            content_type: "application/json",
            body: json!({ "content": content, "allowed_mentions": { "parse": ["users"] } })
                .to_string(),
            proxy: None,
        })
    }

    fn message_request(&self, message: &Message) -> Result<HttpRequest, SinkError> {
        let url = self.webhook_url()?;
        let mut content = format!("**{}**\n{}", message.title, message.message);
        if let Some(click) = &message.click {
            content = format!("{content}\n{click}");
        }
        Ok(HttpRequest {
            url,
            content_type: "application/json",
            body: json!({ "content": content, "allowed_mentions": { "parse": [] } }).to_string(),
            proxy: None,
        })
    }
}

impl Discord {
    fn webhook_url(&self) -> Result<String, SinkError> {
        let url = read_secret(&self.webhook_url_file)?;
        let uri = url
            .parse::<Uri>()
            .ok()
            .filter(|u| u.scheme_str() == Some("https"))
            .ok_or_else(|| {
                SinkError::Malformed(self.webhook_url_file.clone(), "an https webhook URL")
            })?;
        if webhook_allowed(&uri, &self.hosts) {
            Ok(url)
        } else {
            Err(SinkError::HostRefused(self.webhook_url_file.clone()))
        }
    }
}

fn webhook_allowed(uri: &Uri, hosts: &[String]) -> bool {
    let Some(authority) = uri.authority().map(Authority::as_str) else {
        return false;
    };
    let same = |h: &str| h.eq_ignore_ascii_case(authority);
    !authority.contains('@')
        && hosts.iter().any(|h| same(h))
        && (!DISCORD_HOSTS.iter().any(|h| same(h)) || uri.path().starts_with(DISCORD_WEBHOOK_PATH))
}

pub struct Ntfy {
    pub config: NtfyConfig,
    pub render: Render,
}

const TOPIC_MAX: usize = 64;

fn valid_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= TOPIC_MAX
        && topic
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Sink for Ntfy {
    fn name(&self) -> String {
        let server = self.config.server.trim_end_matches('/');
        match &self.config.proxy {
            Some(proxy) => format!("ntfy {server} via {proxy}"),
            None => format!("ntfy {server}"),
        }
    }

    fn request(&self, alert: &Alert) -> Result<HttpRequest, SinkError> {
        let title = self
            .config
            .titles
            .get(&alert.event)
            .cloned()
            .unwrap_or_else(|| alert.title(&self.render));
        let tags = self
            .config
            .tags
            .get(&alert.event)
            .cloned()
            .unwrap_or_default();
        self.post(&Message {
            title,
            message: alert.body(&self.render),
            priority: self.config.priority(&alert.event),
            tags,
            click: self.config.click.clone(),
        })
    }

    fn message_request(&self, message: &Message) -> Result<HttpRequest, SinkError> {
        self.post(message)
    }

    fn delivery(&self) -> NtfyDelivery {
        self.config.delivery
    }
}

impl Ntfy {
    fn post(&self, m: &Message) -> Result<HttpRequest, SinkError> {
        let server = self.config.server.trim_end_matches('/');
        if !(server.starts_with("https://") || server.starts_with("http://")) {
            return Err(SinkError::BadServer(server.to_string()));
        }
        let topic = read_secret(&self.config.topic_file)?;
        if !valid_topic(&topic) {
            return Err(SinkError::Malformed(
                self.config.topic_file.clone(),
                "an ntfy topic (1-64 of A-Z a-z 0-9 - _)",
            ));
        }
        let mut body = json!({
            "topic": topic,
            "title": m.title,
            "message": m.message,
            "markdown": self.render.markdown,
            "priority": m.priority.get(),
            "tags": m.tags,
        });
        if let Some(click) = &m.click {
            body["click"] = json!(click);
        }
        Ok(HttpRequest {
            url: format!("{server}/"),
            content_type: "application/json",
            body: body.to_string(),
            proxy: self.config.proxy.clone(),
        })
    }
}

/// Every backend the config names. More than one may be configured; each
/// delivers on its own.
#[must_use]
pub fn sinks(config: &Config) -> Vec<Box<dyn Sink>> {
    let mut out: Vec<Box<dyn Sink>> = Vec::new();
    if let Some(path) = &config.webhook_url_file {
        out.push(Box::new(Discord {
            webhook_url_file: path.clone(),
            mention: config.mention.clone(),
            hosts: config.webhook_hosts.clone(),
            render: config.render.clone(),
        }));
    }
    if let Some(ntfy) = &config.ntfy {
        for server in ntfy.targets() {
            out.push(Box::new(Ntfy {
                config: NtfyConfig {
                    server,
                    servers: Vec::new(),
                    ..ntfy.clone()
                },
                render: config.render.clone(),
            }));
        }
    }
    out
}

/// # Errors
///
/// Returns why the sink did not deliver: unconfigured secret, transport, or non-2xx.
pub fn deliver(
    sink: &dyn Sink,
    alert: &Alert,
    transport: &dyn Transport,
) -> Result<Sent, SinkError> {
    let request = sink.request(alert)?;
    transmit(&request, sink.delivery(), transport)
}

/// # Errors
///
/// Returns why the sink did not deliver the message.
pub fn deliver_message(
    sink: &dyn Sink,
    message: &Message,
    transport: &dyn Transport,
) -> Result<Sent, SinkError> {
    let request = sink.message_request(message)?;
    transmit(&request, sink.delivery(), transport)
}

fn transmit(
    request: &HttpRequest,
    policy: NtfyDelivery,
    transport: &dyn Transport,
) -> Result<Sent, SinkError> {
    let (outcome, tries) = attempt(request, policy, transport, 0);
    match outcome {
        Err(SinkError::Transport(cause)) if policy.direct_fallback && request.proxy.is_some() => {
            let direct = HttpRequest {
                proxy: None,
                ..request.clone()
            };
            let (fallback, _) = attempt(&direct, policy, transport, tries);
            match fallback {
                Ok(sent) => Ok(Sent {
                    route: Route::DirectFallback,
                    ..sent
                }),
                Err(SinkError::Transport(direct)) => {
                    Err(SinkError::Transport(format!("{cause}; direct: {direct}")))
                }
                Err(e) => Err(e),
            }
        }
        other => other,
    }
}

fn attempt(
    request: &HttpRequest,
    policy: NtfyDelivery,
    transport: &dyn Transport,
    before: u32,
) -> (Result<Sent, SinkError>, u32) {
    let attempts = policy.attempts.max(1);
    let mut pause = Duration::from_millis(policy.backoff_ms);
    let mut last = SinkError::Transport("no attempt was made".into());
    for n in 1..=attempts {
        if n > 1 {
            transport.pause(pause);
            pause = pause.saturating_mul(2);
        }
        match transport.send(request) {
            Ok(status) if (200..300).contains(&status) => {
                return (
                    Ok(Sent {
                        status,
                        route: Route::Configured,
                        tries: before + n,
                    }),
                    before + n,
                );
            }
            Ok(status) if status >= 500 => last = SinkError::Status(status),
            Ok(status) => return (Err(SinkError::Status(status)), before + n),
            Err(cause) => last = SinkError::Transport(cause),
        }
    }
    (Err(last), before + attempts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    struct Recording {
        sent: RefCell<Vec<HttpRequest>>,
        status: u16,
    }

    impl Transport for Recording {
        fn send(&self, request: &HttpRequest) -> Result<u16, String> {
            self.sent.borrow_mut().push(request.clone());
            Ok(self.status)
        }
    }

    fn recording(status: u16) -> Recording {
        Recording {
            sent: RefCell::new(Vec::new()),
            status,
        }
    }

    fn alert(event: &str) -> Alert {
        Alert {
            event: event.into(),
            host: "ryn".into(),
            session: "abcd1234".into(),
            context: None,
        }
    }

    fn secret(dir: &tempfile::TempDir, name: &str, value: &str) -> PathBuf {
        let p = dir.path().join(name);
        std::fs::write(&p, value).unwrap();
        p
    }

    fn ntfy(topic_file: PathBuf) -> Ntfy {
        Ntfy {
            config: NtfyConfig {
                server: "https://ntfy.example/".into(),
                servers: Vec::new(),
                topic_file,
                priorities: BTreeMap::from([("Stop".into(), 5), ("Notification".into(), 4)]),
                tags: BTreeMap::from([("Stop".into(), vec!["white_check_mark".into()])]),
                titles: BTreeMap::new(),
                click: None,
                proxy: None,
                delivery: NtfyDelivery::default(),
            },
            render: Render::default(),
        }
    }

    #[test]
    fn ntfy_request_carries_topic_in_the_body_and_the_event_priority() {
        let dir = tempfile::tempdir().unwrap();
        let sink = ntfy(secret(&dir, "topic", "Abc_def-123\n"));
        let req = sink.request(&alert("Stop")).unwrap();
        assert_eq!(req.url, "https://ntfy.example/");
        assert!(
            !req.url.contains("Abc_def"),
            "the topic stays out of the URL"
        );
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["topic"], "Abc_def-123");
        assert_eq!(body["priority"], 5);
        assert_eq!(body["title"], "Claude finished");
        assert_eq!(body["message"], "ryn · Stop · session abcd1234");
        assert_eq!(body["tags"], serde_json::json!(["white_check_mark"]));

        let body: serde_json::Value =
            serde_json::from_str(&sink.request(&alert("Notification")).unwrap().body).unwrap();
        assert_eq!(body["priority"], 4);
        let body: serde_json::Value =
            serde_json::from_str(&sink.request(&alert("SessionEnd")).unwrap().body).unwrap();
        assert_eq!(body["priority"], 3);
    }

    #[test]
    fn the_transport_dials_ipv4_only_so_a_host_without_a_v6_route_still_delivers() {
        let t = Ureq::new(Duration::from_secs(5));
        assert_eq!(
            t.agent.config().ip_family(),
            ureq::config::IpFamily::Ipv4Only
        );
    }

    #[test]
    fn ntfy_refuses_a_missing_or_malformed_topic_without_echoing_it() {
        let dir = tempfile::tempdir().unwrap();
        let missing = ntfy(dir.path().join("absent"));
        assert!(matches!(
            missing.request(&alert("Stop")),
            Err(SinkError::Missing(_))
        ));
        let bad = ntfy(secret(&dir, "topic", "has spaces zq7xv"));
        let err = bad.request(&alert("Stop")).unwrap_err();
        assert!(matches!(err, SinkError::Malformed(..)));
        assert!(!err.to_string().contains("zq7xv"));
        let empty = ntfy(secret(&dir, "empty", "  \n"));
        assert!(matches!(
            empty.request(&alert("Stop")),
            Err(SinkError::Empty(_))
        ));
    }

    #[test]
    fn discord_request_keeps_working() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Discord {
            webhook_url_file: secret(&dir, "hook", "https://discord.com/api/webhooks/1/x\n"),
            mention: "<@42>".into(),
            hosts: DISCORD_HOSTS.map(String::from).to_vec(),
            render: Render::default(),
        };
        let req = sink.request(&alert("Notification")).unwrap();
        assert_eq!(req.url, "https://discord.com/api/webhooks/1/x");
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(
            body["content"],
            "<@42> **Claude is waiting on you** — ryn · Notification · session abcd1234"
        );
    }

    fn discord(dir: &tempfile::TempDir, url: &str, hosts: &[&str]) -> Discord {
        Discord {
            webhook_url_file: secret(dir, "hook", url),
            mention: String::new(),
            hosts: hosts.iter().map(ToString::to_string).collect(),
            render: Render::default(),
        }
    }

    fn composed() -> Message {
        Message {
            title: "t".into(),
            message: "m".into(),
            priority: Priority::DEFAULT,
            tags: Vec::new(),
            click: None,
        }
    }

    #[test]
    fn only_a_discord_webhook_passes_by_default_and_nothing_else_is_sent_or_echoed() {
        let dir = tempfile::tempdir().unwrap();
        for url in [
            "https://evil.example/collect-zq7xv",
            "https://discord.com.evil.example/api/webhooks/1/zq7xv",
            "https://evil.example/https://discord.com/api/webhooks/1/zq7xv",
            "https://discord.com@evil.example/api/webhooks/1/zq7xv",
            "https://user:zq7xv@discord.com/api/webhooks/1/x",
            "https://discord.com:8443/api/webhooks/1/zq7xv",
            "https://discord.com/not/a/webhook/zq7xv",
            "https://discord.community/api/webhooks/1/zq7xv",
        ] {
            let sink = discord(&dir, url, &DISCORD_HOSTS);
            let t = recording(200);
            let err = deliver(&sink, &alert("Stop"), &t).unwrap_err();
            assert!(matches!(err, SinkError::HostRefused(_)), "{url}: {err:?}");
            assert!(!err.to_string().contains("zq7xv"), "{url}");
            assert!(!err.to_string().contains("evil"), "{url}");
            assert_eq!(
                deliver_message(&sink, &composed(), &t).unwrap_err(),
                err,
                "{url}"
            );
            assert!(t.sent.borrow().is_empty(), "{url}");
        }
        for url in [
            "http://discord.com/api/webhooks/1/zq7xv",
            "https://evil.example\\@discord.com/api/webhooks/1/zq7xv",
            "not a url zq7xv",
        ] {
            let sink = discord(&dir, url, &DISCORD_HOSTS);
            let t = recording(200);
            let err = deliver(&sink, &alert("Stop"), &t).unwrap_err();
            assert!(matches!(err, SinkError::Malformed(..)), "{url}: {err:?}");
            assert!(!err.to_string().contains("zq7xv"), "{url}");
            assert!(t.sent.borrow().is_empty(), "{url}");
        }
    }

    #[test]
    fn a_discord_webhook_is_delivered_on_either_domain_in_any_case() {
        let dir = tempfile::tempdir().unwrap();
        for url in [
            "https://discord.com/api/webhooks/1/x",
            "https://discordapp.com/api/webhooks/1/x?wait=true",
            "https://DISCORD.com/api/webhooks/1/x",
        ] {
            let sink = discord(&dir, url, &DISCORD_HOSTS);
            let t = recording(204);
            assert_eq!(
                deliver(&sink, &alert("Stop"), &t).map(|s| s.status),
                Ok(204),
                "{url}"
            );
            assert_eq!(t.sent.borrow()[0].url, url);
        }
    }

    #[test]
    fn an_allowed_host_is_matched_whole_with_its_port() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = ["hooks.example", "chat.example:8443"];
        for url in [
            "https://hooks.example/any/path",
            "https://chat.example:8443/x",
        ] {
            assert!(discord(&dir, url, &hosts).webhook_url().is_ok(), "{url}");
        }
        for url in [
            "https://hooks.example:8443/x",
            "https://chat.example/x",
            "https://sub.hooks.example/x",
            "https://discord.com/api/webhooks/1/x",
        ] {
            assert!(
                matches!(
                    discord(&dir, url, &hosts).webhook_url(),
                    Err(SinkError::HostRefused(_))
                ),
                "{url}"
            );
        }
        assert!(
            discord(&dir, "https://discord.com/api/webhooks/1/x", &[])
                .webhook_url()
                .is_err()
        );
    }

    #[test]
    fn sinks_hand_the_configured_hosts_to_discord() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            webhook_url_file: Some(secret(&dir, "hook", "https://hooks.example/x")),
            ..Config::default()
        };
        assert!(sinks(&config)[0].request(&alert("Stop")).is_err());
        let config = Config {
            webhook_hosts: vec!["hooks.example".into()],
            ..config
        };
        assert!(sinks(&config)[0].request(&alert("Stop")).is_ok());
    }

    #[test]
    fn both_backends_deliver_independently() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            webhook_url_file: Some(dir.path().join("no-webhook")),
            ntfy: Some(ntfy(secret(&dir, "topic", "t0p1c")).config),
            ..Config::default()
        };
        let all = sinks(&config);
        assert_eq!(
            all.iter().map(|s| s.name()).collect::<Vec<_>>(),
            ["discord", "ntfy https://ntfy.example"]
        );
        let t = recording(200);
        let results: Vec<_> = all
            .iter()
            .map(|s| deliver(s.as_ref(), &alert("Stop"), &t).map(|d| d.status))
            .collect();
        assert!(matches!(results[0], Err(SinkError::Missing(_))));
        assert_eq!(results[1], Ok(200));
        assert_eq!(t.sent.borrow().len(), 1);
    }

    struct Down {
        host: &'static str,
        sent: RefCell<Vec<String>>,
    }

    impl Transport for Down {
        fn send(&self, request: &HttpRequest) -> Result<u16, String> {
            self.sent.borrow_mut().push(request.url.clone());
            if request.url.contains(self.host) {
                Err("timed out".into())
            } else {
                Ok(200)
            }
        }
    }

    #[test]
    fn an_ntfy_proxy_rides_every_ntfy_request_and_names_the_backend() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            ntfy: Some(NtfyConfig {
                servers: vec!["https://ntfy.sh".into(), "https://fleet.example".into()],
                proxy: Some("socks5h://relay.example:11081".into()),
                ..ntfy(secret(&dir, "topic", "t0p1c")).config
            }),
            ..Config::default()
        };
        let all = sinks(&config);
        assert_eq!(
            all.iter().map(|s| s.name()).collect::<Vec<_>>(),
            [
                "ntfy https://ntfy.sh via socks5h://relay.example:11081",
                "ntfy https://fleet.example via socks5h://relay.example:11081"
            ]
        );
        for s in &all {
            assert_eq!(
                s.request(&alert("Stop")).unwrap().proxy.as_deref(),
                Some("socks5h://relay.example:11081")
            );
        }
        let direct = ntfy(secret(&dir, "topic2", "t0p1c"));
        assert_eq!(direct.request(&alert("Stop")).unwrap().proxy, None);
    }

    #[test]
    fn every_ntfy_server_gets_its_own_copy_and_one_down_leaves_the_others_delivering() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            ntfy: Some(NtfyConfig {
                servers: vec![
                    "https://fleet.example:2586/".into(),
                    "https://ntfy.sh".into(),
                ],
                ..ntfy(secret(&dir, "topic", "t0p1c")).config
            }),
            ..Config::default()
        };
        let all = sinks(&config);
        assert_eq!(
            all.iter().map(|s| s.name()).collect::<Vec<_>>(),
            ["ntfy https://fleet.example:2586", "ntfy https://ntfy.sh"]
        );
        let t = Down {
            host: "ntfy.sh",
            sent: RefCell::new(Vec::new()),
        };
        let results: Vec<_> = all
            .iter()
            .map(|s| deliver_message(s.as_ref(), &composed(), &t).map(|d| d.status))
            .collect();
        assert_eq!(results[0], Ok(200));
        assert_eq!(results[1], Err(SinkError::Transport("timed out".into())));
        assert_eq!(
            *t.sent.borrow(),
            ["https://fleet.example:2586/", "https://ntfy.sh/"]
        );
    }

    #[test]
    fn a_message_carries_its_own_title_priority_tags_and_click() {
        let dir = tempfile::tempdir().unwrap();
        let sink = ntfy(secret(&dir, "topic", "t0p1c"));
        let m: Message = serde_json::from_str(
            r#"{"title":"rio sui: failed","message":"origin down","priority":5,"tags":["rotating_light"],"click":"https://e.example/x"}"#,
        )
        .unwrap();
        let req = sink.message_request(&m).unwrap();
        assert!(!req.url.contains("t0p1c"));
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["title"], "rio sui: failed");
        assert_eq!(body["priority"], 5);
        assert_eq!(body["tags"], serde_json::json!(["rotating_light"]));
        assert_eq!(body["click"], "https://e.example/x");
        assert!(
            serde_json::from_str::<Message>(r#"{"title":"a","message":"b","priority":9}"#).is_err()
        );
        let d: Message = serde_json::from_str(r#"{"title":"a","message":"b"}"#).unwrap();
        assert_eq!(d.priority, Priority::DEFAULT);
    }

    #[test]
    fn a_non_2xx_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let sink = ntfy(secret(&dir, "topic", "t"));
        assert_eq!(
            deliver(&sink, &alert("Stop"), &recording(429)),
            Err(SinkError::Status(429))
        );
    }

    struct Scripted {
        answers: RefCell<Vec<Result<u16, String>>>,
        sent: RefCell<Vec<Option<String>>>,
        paused: RefCell<Vec<Duration>>,
    }

    impl Transport for Scripted {
        fn send(&self, request: &HttpRequest) -> Result<u16, String> {
            self.sent.borrow_mut().push(request.proxy.clone());
            let mut a = self.answers.borrow_mut();
            if a.is_empty() { Ok(200) } else { a.remove(0) }
        }

        fn pause(&self, length: Duration) {
            self.paused.borrow_mut().push(length);
        }
    }

    fn scripted(answers: Vec<Result<u16, String>>) -> Scripted {
        Scripted {
            answers: RefCell::new(answers),
            sent: RefCell::new(Vec::new()),
            paused: RefCell::new(Vec::new()),
        }
    }

    const RELAY: &str = "socks5h://relay.example:11081";

    fn proxied(dir: &tempfile::TempDir, delivery: NtfyDelivery) -> Ntfy {
        let mut sink = ntfy(secret(dir, "topic", "t0p1c"));
        sink.config.proxy = Some(RELAY.into());
        sink.config.delivery = delivery;
        sink
    }

    fn timeout() -> Result<u16, String> {
        Err("timeout".into())
    }

    #[test]
    fn a_proxied_send_is_tried_again_with_doubling_backoff_on_transport_failure_and_5xx() {
        let dir = tempfile::tempdir().unwrap();
        let sink = proxied(
            &dir,
            NtfyDelivery {
                attempts: 3,
                backoff_ms: 500,
                direct_fallback: false,
            },
        );
        let t = scripted(vec![timeout(), Ok(503), Ok(200)]);
        let sent = deliver_message(&sink, &composed(), &t).unwrap();
        assert_eq!(
            sent,
            Sent {
                status: 200,
                route: Route::Configured,
                tries: 3
            }
        );
        assert_eq!(*t.sent.borrow(), vec![Some(RELAY.to_string()); 3]);
        assert_eq!(
            *t.paused.borrow(),
            [Duration::from_millis(500), Duration::from_millis(1000)]
        );
    }

    #[test]
    fn a_429_or_other_answer_is_not_tried_again_and_never_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let sink = proxied(
            &dir,
            NtfyDelivery {
                attempts: 3,
                backoff_ms: 500,
                direct_fallback: true,
            },
        );
        let t = scripted(vec![Ok(429)]);
        assert_eq!(
            deliver(&sink, &alert("Stop"), &t),
            Err(SinkError::Status(429))
        );
        assert_eq!(t.sent.borrow().len(), 1);
        assert!(t.paused.borrow().is_empty());
    }

    #[test]
    fn an_unreachable_proxy_falls_back_to_a_direct_send_only_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let on = proxied(
            &dir,
            NtfyDelivery {
                attempts: 2,
                backoff_ms: 100,
                direct_fallback: true,
            },
        );
        let t = scripted(vec![timeout(), timeout(), Ok(200)]);
        let sent = deliver_message(&on, &composed(), &t).unwrap();
        assert_eq!(
            sent,
            Sent {
                status: 200,
                route: Route::DirectFallback,
                tries: 3
            }
        );
        assert_eq!(
            *t.sent.borrow(),
            [Some(RELAY.to_string()), Some(RELAY.to_string()), None]
        );

        let off = proxied(
            &dir,
            NtfyDelivery {
                attempts: 2,
                backoff_ms: 100,
                direct_fallback: false,
            },
        );
        let t = scripted(vec![timeout(), timeout(), Ok(200)]);
        assert_eq!(
            deliver_message(&off, &composed(), &t),
            Err(SinkError::Transport("timeout".into()))
        );
        assert_eq!(
            *t.sent.borrow(),
            [Some(RELAY.to_string()), Some(RELAY.to_string())]
        );
    }

    #[test]
    fn a_failed_fallback_names_both_routes_and_a_direct_sink_has_no_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let on = proxied(
            &dir,
            NtfyDelivery {
                attempts: 1,
                backoff_ms: 100,
                direct_fallback: true,
            },
        );
        let t = scripted(vec![timeout(), Err("refused".into())]);
        assert_eq!(
            deliver_message(&on, &composed(), &t),
            Err(SinkError::Transport("timeout; direct: refused".into()))
        );
        let mut direct = ntfy(secret(&dir, "topic2", "t0p1c"));
        direct.config.delivery = NtfyDelivery {
            attempts: 1,
            backoff_ms: 100,
            direct_fallback: true,
        };
        let t = scripted(vec![timeout(), Ok(200)]);
        assert!(deliver_message(&direct, &composed(), &t).is_err());
        assert_eq!(t.sent.borrow().len(), 1);
    }

    #[test]
    fn the_default_delivery_is_the_single_attempt_noroshi_always_made() {
        let dir = tempfile::tempdir().unwrap();
        let sink = proxied(&dir, NtfyDelivery::default());
        let t = scripted(vec![timeout(), Ok(200)]);
        assert!(deliver_message(&sink, &composed(), &t).is_err());
        assert_eq!(t.sent.borrow().len(), 1);
        let cfg: NtfyConfig =
            serde_yaml::from_str("topic_file: /t\nproxy: socks5h://r:1\n").unwrap();
        assert_eq!(cfg.delivery, NtfyDelivery::default());
        let cfg: NtfyConfig = serde_yaml::from_str(
            "topic_file: /t\ndelivery: {attempts: 3, direct_fallback: true}\n",
        )
        .unwrap();
        assert_eq!(
            cfg.delivery,
            NtfyDelivery {
                attempts: 3,
                backoff_ms: 1000,
                direct_fallback: true
            }
        );
    }
}

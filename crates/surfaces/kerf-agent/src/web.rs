//! The web, for Kerf's own agent: `web_search` and `web_fetch`.
//!
//! A search is the model service's own (Anthropic's web search tool, OpenAI's), asked in a
//! request of its own beside the conversation: Kerf keeps no search service and no key for
//! one, and what the search's blocks look like on each API stays out of the conversation's
//! transcript. A service that is not the provider's own (a base URL of the person's, Kerf's
//! hosted model) is not known to search, and has `web_fetch` alone.
//!
//! A fetch is Kerf's own request to a public address. What an agent reads on the web may
//! ask it for anything, so a page's address is never one of this machine's or its network's
//! ([`public`]): a page cannot have the agent read a router, a local service or a cloud
//! host's metadata back to it.

use crate::provider::{JsonHttpClient, DEFAULT_ANTHROPIC_MODEL, DEFAULT_OPENAI_MODEL};
use crate::{AgentTool, ProviderName, ToolMap};
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

/// The provider's own search, newest first: a model too old for one is asked with the next.
const ANTHROPIC_SEARCH_TOOLS: [&str; 2] = ["web_search_20260209", "web_search_20250305"];
/// The most searches one `web_search` makes.
const MAX_SEARCHES: u32 = 4;
/// The most a paused search is gone on with.
const MAX_CONTINUES: usize = 3;
/// The most of a page that is read, in bytes, and handed on, in characters.
const MAX_PAGE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PAGE_CHARS: usize = 40_000;
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

const SEARCH_DOC: &str = "Search the web. Answers with what was found and the pages it came \
from (title and URL). Use it for anything that may have changed or that you are not sure of: \
a library's current API, a reference, a price, a fact. Read a page in full with `web_fetch`.";

const FETCH_DOC: &str = "Read a public web page (http or https) as text. Answers with its \
title and text, cut at `maxChars`; pass `from` to read on from where the last answer was cut.";

/// What a page is read with: the web's, or a test's.
pub trait PageFetcher: Send + Sync {
    fn get(&self, url: &str) -> Result<Page, String>;
}

/// A page as it came.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// Where it was read from, after any redirects.
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

/// Who searches, and with what.
pub struct WebOptions {
    pub provider: ProviderName,
    pub api_key: Option<String>,
    /// The service asked, where it is not the provider's own.
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// Kerf's hosted model: the provider's protocol, not known to be its search.
    pub hosted: bool,
}

/// Add `web_fetch`, and `web_search` where the service is one that searches, to `tools`.
pub fn add_web_tools(tools: &mut ToolMap, options: WebOptions) {
    add_web_tools_with(
        tools,
        options,
        Arc::new(crate::provider::UreqHttpClient::new(Duration::from_secs(
            180,
        ))),
        public_web(),
    );
}

/// As [`add_web_tools`], with the clients a test stands in for.
pub fn add_web_tools_with(
    tools: &mut ToolMap,
    options: WebOptions,
    client: Arc<dyn JsonHttpClient>,
    fetcher: Arc<dyn PageFetcher>,
) {
    let own = !options.hosted
        && options
            .base_url
            .as_deref()
            .is_none_or(|url| url.trim().is_empty() || own_service(options.provider, url));
    if own {
        tools.insert(
            "web_search".to_owned(),
            AgentTool::new(
                "web_search",
                SEARCH_DOC,
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["query"],
                    "properties": {"query": {"type": "string", "description": "What to look for."}}
                }),
                move |input| {
                    let query = input["query"].as_str().unwrap_or_default().trim();
                    if query.is_empty() {
                        return Err("give a query".to_owned());
                    }
                    search(client.as_ref(), &options, query)
                },
            ),
        );
    }
    tools.insert(
        "web_fetch".to_owned(),
        AgentTool::new(
            "web_fetch",
            FETCH_DOC,
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["url"],
                "properties": {
                    "url": {"type": "string", "description": "The page's address, http or https."},
                    "from": {"type": "integer", "minimum": 0, "description": "The character to read on from."},
                    "maxChars": {"type": "integer", "minimum": 1, "maximum": MAX_PAGE_CHARS}
                }
            }),
            move |input| {
                let url = input["url"].as_str().unwrap_or_default().trim();
                let from = input["from"].as_u64().unwrap_or(0) as usize;
                let most = input["maxChars"]
                    .as_u64()
                    .map_or(MAX_PAGE_CHARS, |most| (most as usize).clamp(1, MAX_PAGE_CHARS));
                fetch(fetcher.as_ref(), url, from, most)
            },
        ),
    );
}

/// Whether `url` is `provider`'s own service.
fn own_service(provider: ProviderName, url: &str) -> bool {
    let host = url
        .trim()
        .trim_start_matches("https://")
        .split(['/', ':'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    url.trim().starts_with("https://")
        && match provider {
            ProviderName::Anthropic => host == "api.anthropic.com",
            ProviderName::Openai => host == "api.openai.com",
        }
}

/// What the web says of `query`, as the provider's own search found it: an answer and
/// the pages it came from.
pub fn search(
    client: &dyn JsonHttpClient,
    options: &WebOptions,
    query: &str,
) -> Result<Value, String> {
    let asked = format!(
        "Search the web for the following and report what you find, plainly and in full, \
         with the facts and figures as the pages give them. Do not answer from memory.\n\n{query}"
    );
    match options.provider {
        ProviderName::Anthropic => search_anthropic(client, options, &asked),
        ProviderName::Openai => search_openai(client, options, &asked),
    }
}

fn search_anthropic(
    client: &dyn JsonHttpClient,
    options: &WebOptions,
    asked: &str,
) -> Result<Value, String> {
    let url = format!("{}/messages", base(options, "https://api.anthropic.com/v1"));
    let mut headers = vec![
        ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
        ("content-type".to_owned(), "application/json".to_owned()),
    ];
    if let Some(key) = &options.api_key {
        headers.push(("x-api-key".to_owned(), key.clone()));
    }
    let model = options.model.as_deref().unwrap_or(DEFAULT_ANTHROPIC_MODEL);
    let mut failure = String::new();
    for tool in ANTHROPIC_SEARCH_TOOLS {
        let mut messages = vec![json!({"role": "user", "content": asked})];
        let mut answer = String::new();
        let mut sources = Vec::new();
        let mut refused = None;
        for _ in 0..=MAX_CONTINUES {
            let body = json!({
                "model": model,
                "max_tokens": 8000,
                "tools": [{"type": tool, "name": "web_search", "max_uses": MAX_SEARCHES}],
                "messages": messages,
            });
            let said = match client.post_json(&url, &headers, &body) {
                Ok(said) => said,
                Err(error) => {
                    refused = Some(error.to_string());
                    break;
                }
            };
            let blocks = said["content"].as_array().cloned().unwrap_or_default();
            for block in &blocks {
                match block["type"].as_str() {
                    Some("text") => answer.push_str(block["text"].as_str().unwrap_or_default()),
                    Some("web_search_tool_result") => match &block["content"] {
                        // Its pages; a search that failed has one object, with why.
                        Value::Array(found) => sources.extend(found.iter().filter_map(source)),
                        failed => {
                            if let Some(code) = failed["error_code"].as_str() {
                                failure = format!("the search failed: {code}");
                            }
                        }
                    },
                    _ => {}
                }
            }
            // A long search hands the turn back to be gone on with, as it stands.
            if said["stop_reason"] != "pause_turn" {
                break;
            }
            messages.push(json!({"role": "assistant", "content": blocks}));
        }
        match refused {
            // A model this search is too new for is asked with the one before it.
            Some(error) if answer.is_empty() => failure = error,
            _ => return found(answer, sources, &failure),
        }
    }
    Err(format!("the web could not be searched: {failure}"))
}

fn search_openai(
    client: &dyn JsonHttpClient,
    options: &WebOptions,
    asked: &str,
) -> Result<Value, String> {
    let url = format!("{}/responses", base(options, "https://api.openai.com/v1"));
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    if let Some(key) = &options.api_key {
        headers.push(("authorization".to_owned(), format!("Bearer {key}")));
    }
    let body = json!({
        "model": options.model.as_deref().unwrap_or(DEFAULT_OPENAI_MODEL),
        "tools": [{"type": "web_search"}],
        "input": asked,
    });
    let said = client
        .post_json(&url, &headers, &body)
        .map_err(|error| format!("the web could not be searched: {error}"))?;
    let mut answer = String::new();
    let mut sources = Vec::new();
    for item in said["output"].as_array().into_iter().flatten() {
        if item["type"] != "message" {
            continue;
        }
        for part in item["content"].as_array().into_iter().flatten() {
            if part["type"] != "output_text" {
                continue;
            }
            answer.push_str(part["text"].as_str().unwrap_or_default());
            sources.extend(
                part["annotations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|note| note["type"] == "url_citation")
                    .filter_map(source),
            );
        }
    }
    found(answer, sources, "")
}

fn base<'a>(options: &'a WebOptions, own: &'a str) -> &'a str {
    options
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or(own)
        .trim_end_matches('/')
}

fn source(found: &Value) -> Option<Value> {
    let url = found["url"].as_str().filter(|url| !url.is_empty())?;
    Some(json!({"title": found["title"].as_str().unwrap_or_default(), "url": url}))
}

fn found(answer: String, mut sources: Vec<Value>, failure: &str) -> Result<Value, String> {
    let mut seen = std::collections::BTreeSet::new();
    sources.retain(|source| seen.insert(source["url"].as_str().unwrap_or_default().to_owned()));
    if answer.trim().is_empty() && sources.is_empty() {
        return Err(if failure.is_empty() {
            "the search found nothing".to_owned()
        } else {
            failure.to_owned()
        });
    }
    Ok(json!({"answer": answer.trim(), "sources": sources}))
}

/// The page at `url` as text: `most` characters of it from `from`, and where to read on.
pub fn fetch(
    fetcher: &dyn PageFetcher,
    url: &str,
    from: usize,
    most: usize,
) -> Result<Value, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("give an http or https address".to_owned());
    }
    let page = fetcher.get(url)?;
    if !(200..300).contains(&page.status) {
        return Err(format!("{} answered {}", page.url, page.status));
    }
    let kind = page.content_type.to_ascii_lowercase();
    let (title, text) = if kind.contains("html") || looks_like_html(&page.body) {
        read_html(&page.body)
    } else if kind.is_empty()
        || kind.starts_with("text/")
        || ["json", "xml", "javascript", "yaml", "toml"]
            .iter()
            .any(|word| kind.contains(word))
    {
        (String::new(), page.body)
    } else {
        return Err(format!("{} is {kind}, not a page of text", page.url));
    };
    let chars = text.chars().count();
    let shown: String = text.chars().skip(from).take(most).collect();
    let end = from.saturating_add(shown.chars().count());
    let mut answer = json!({"url": page.url, "title": title, "text": shown, "chars": chars});
    if end < chars {
        answer["next"] = json!(end);
    }
    Ok(answer)
}

fn looks_like_html(body: &str) -> bool {
    let start: String = body
        .chars()
        .take(512)
        .collect::<String>()
        .to_ascii_lowercase();
    start.contains("<!doctype html") || start.contains("<html")
}

/// The elements whose insides are not the page's words.
const UNREAD: [&str; 6] = ["script", "style", "noscript", "svg", "template", "head"];
/// The elements a line ends at.
const BLOCKS: [&str; 22] = [
    "p",
    "div",
    "br",
    "li",
    "ul",
    "ol",
    "tr",
    "table",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "header",
    "footer",
    "pre",
    "blockquote",
    "nav",
    "main",
];

/// `html`'s title and its words: tags gone, a line for each block, entities read.
fn read_html(html: &str) -> (String, String) {
    let lower = html.to_ascii_lowercase();
    let title = lower
        .find("<title")
        .and_then(|at| lower[at..].find('>').map(|close| at + close + 1))
        .and_then(|start| {
            lower[start..]
                .find("</title")
                .map(|end| &html[start..start + end])
        })
        .map(|title| {
            entities(title)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let mut text = String::new();
    let mut at = 0;
    while let Some(open) = lower[at..].find('<') {
        text.push_str(&html[at..at + open]);
        let tag_start = at + open;
        if lower[tag_start..].starts_with("<!--") {
            at = lower[tag_start..]
                .find("-->")
                .map_or(html.len(), |end| tag_start + end + 3);
            continue;
        }
        let Some(close) = lower[tag_start..].find('>') else {
            at = html.len();
            break;
        };
        let inside = &lower[tag_start + 1..tag_start + close];
        let name: String = inside
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        at = tag_start + close + 1;
        if !inside.starts_with('/') && UNREAD.contains(&name.as_str()) {
            let end = format!("</{name}");
            at = lower[at..]
                .find(&end)
                .and_then(|found| {
                    lower[at + found..]
                        .find('>')
                        .map(|close| at + found + close + 1)
                })
                .unwrap_or(html.len());
        } else if BLOCKS.contains(&name.as_str()) {
            text.push('\n');
        }
    }
    text.push_str(&html[at.min(html.len())..]);
    let text = entities(&text);
    let mut lines = Vec::new();
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !line.is_empty() {
            lines.push(line);
        }
    }
    (title, lines.join("\n"))
}

fn entities(text: &str) -> String {
    let mut read = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        read.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.bytes().take(12).position(|byte| byte == b';');
        let named = end.and_then(|end| {
            let name = &rest[1..end];
            let one = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|n| n.parse().ok()))
                    .and_then(char::from_u32),
            };
            one.map(|one| (one, end + 1))
        });
        match named {
            Some((one, past)) => {
                read.push(one);
                rest = &rest[past..];
            }
            None => {
                read.push('&');
                rest = &rest[1..];
            }
        }
    }
    read.push_str(rest);
    read
}

/// Whether `address` is one of the public internet's: not this machine's, its network's,
/// a link's own, or a cloud host's metadata service's.
pub fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                // Carrier-grade NAT, and the reserved top.
                || (a == 100 && (64..128).contains(&b))
                || a >= 240
                || a == 0)
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => public(IpAddr::V4(v4)),
            None => {
                let first = v6.segments()[0];
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    // Unique local (fc00::/7) and link-local (fe80::/10).
                    || (first & 0xfe00) == 0xfc00
                    || (first & 0xffc0) == 0xfe80)
            }
        },
    }
}

/// What [`add_web_tools`] reads pages with.
pub fn public_web() -> Arc<dyn PageFetcher> {
    Arc::new(PublicWeb)
}

/// The public web: every connection a fetch makes, a redirect's too, is to an address
/// that [`public`] passes, checked on the address connected to and not on a lookup before.
struct PublicWeb;

#[derive(Debug)]
struct PublicResolver(ureq::unversioned::resolver::DefaultResolver);

impl ureq::unversioned::resolver::Resolver for PublicResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let found = self.0.resolve(uri, config, timeout)?;
        let mut kept = self.empty();
        for address in found
            .iter()
            .filter(|address: &&SocketAddr| public(address.ip()))
        {
            kept.push(*address);
        }
        if kept.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(kept)
    }
}

impl PageFetcher for PublicWeb {
    fn get(&self, url: &str) -> Result<Page, String> {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(FETCH_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(5)
            // A proxy of the environment's would be asked for the address instead.
            .proxy(None)
            .user_agent("Mozilla/5.0 (compatible; Kerf)")
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            PublicResolver(ureq::unversioned::resolver::DefaultResolver::default()),
        );
        let mut response = agent.get(url).call().map_err(|error| match error {
            ureq::Error::HostNotFound => {
                format!("{url} is not an address on the public web")
            }
            error => format!("{url} could not be read: {error}"),
        })?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let read = ureq::ResponseExt::get_uri(&response).to_string();
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_PAGE_BYTES)
            .lossy_utf8(true)
            .read_to_string()
            .map_err(|error| format!("{url} could not be read: {error}"))?;
        Ok(Page {
            url: read,
            status,
            content_type,
            body,
        })
    }
}

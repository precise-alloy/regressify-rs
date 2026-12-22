use std::collections::{BTreeMap, HashSet};

use anyhow::{Result, anyhow, ensure};
use regex::{Captures, Regex};
use reqwest::{Url, header::HeaderName};

use crate::types::RequestOverride;

pub(super) fn resolve(scopes: [Option<&[RequestOverride]>; 3]) -> Vec<RequestOverride> {
    let mut seen = HashSet::new();
    let mut rules = Vec::new();
    for scope in scopes.into_iter().flatten() {
        if scope.is_empty() {
            break;
        }
        for rule in scope {
            let key = if rule.regex {
                rule.from.clone()
            } else {
                Url::parse(&rule.from)
                    .map(String::from)
                    .unwrap_or_else(|_| rule.from.clone())
            };
            // A disabled matcher masks only that inherited rule, not overlapping patterns.
            if seen.insert((rule.regex, key)) && !rule.disabled {
                rules.push(rule.clone());
            }
        }
    }
    rules
}

pub(crate) fn validate(scope: &str, rules: Option<&[RequestOverride]>) -> Result<()> {
    for (index, rule) in rules.into_iter().flatten().enumerate() {
        Rule::compile(rule)
            .map_err(|error| anyhow!("{scope} requestOverrides entry #{}: {error}", index + 1))?;
    }
    Ok(())
}

enum Matcher {
    Exact(Url),
    Pattern(Regex),
}

pub(crate) struct Rule {
    matcher: Matcher,
    to: Option<Template>,
    headers: BTreeMap<String, Option<Template>>,
}

#[derive(Default)]
pub(crate) struct Changes {
    pub url: Option<Url>,
    pub headers: BTreeMap<String, Option<String>>,
}

impl Rule {
    pub(crate) fn compile(rule: &RequestOverride) -> Result<Self> {
        ensure!(
            rule.disabled == (rule.to.is_none() && rule.headers.is_empty()),
            "provide to or nonempty headers, or use disabled: true alone"
        );
        let matcher = if rule.regex {
            // Validate the expression on its own before enclosing alternatives in anchors.
            ensure!(
                !rule.from.trim().is_empty() && Regex::new(&rule.from).is_ok(),
                "from must be a valid nonblank Rust regex"
            );
            Matcher::Pattern(
                Regex::new(&format!(r"\A(?:{})\z", rule.from))
                    // A trailing (?x) comment can consume the closing anchor.
                    // Retry only on failure: newlines are literal outside extended mode.
                    .or_else(|_| Regex::new(&format!("\\A(?:{}\n)\\z", rule.from)))
                    .map_err(|_| anyhow!("invalid full-URL regex in from"))?,
            )
        } else {
            Matcher::Exact(http_url(&rule.from)?)
        };
        let to = if let Some(to) = &rule.to {
            let url = http_url(to)?;
            match &matcher {
                Matcher::Exact(from) => ensure!(
                    from.scheme() == url.scheme(),
                    "to must use the same protocol as from"
                ),
                Matcher::Pattern(_) => {
                    ensure!(!authority(to)?.contains('$'), "to must have a fixed origin")
                }
            }
            Some(Template::parse(to, &matcher)?)
        } else {
            None
        };
        let mut headers = BTreeMap::new();
        for (key, value) in &rule.headers {
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|_| anyhow!("invalid request header name"))?;
            let name = name.as_str();
            ensure!(
                !name.starts_with("sec-")
                    && !name.starts_with("proxy-")
                    && !matches!(
                        name,
                        "authorization"
                            | "cookie"
                            | "cookie2"
                            | "origin"
                            | "host"
                            | "connection"
                            | "content-length"
                            | "transfer-encoding"
                            | "accept-encoding"
                            | "keep-alive"
                            | "te"
                            | "trailer"
                            | "upgrade"
                            | "expect"
                            | "via"
                            | "access-control-request-headers"
                            | "access-control-request-method"
                    ),
                "credential and browser-controlled headers cannot be overridden"
            );
            // Chromium restores these defaults at the HTTP layer after Fetch.
            ensure!(
                value.is_some() || !matches!(name, "user-agent" | "accept-language"),
                "User-Agent and Accept-Language cannot be removed; provide a replacement string"
            );
            let template = value
                .as_deref()
                .map(|text| {
                    validate_header(text)?;
                    Template::parse(text, &matcher)
                })
                .transpose()?;
            ensure!(
                headers.insert(name.to_owned(), template).is_none(),
                "duplicate case-insensitive request header"
            );
        }
        Ok(Self {
            matcher,
            to,
            headers,
        })
    }

    pub(crate) fn apply(&self, source: &Url) -> Result<Option<Changes>> {
        let captures = match &self.matcher {
            Matcher::Exact(url) if source == url => None,
            Matcher::Exact(_) => return Ok(None),
            Matcher::Pattern(pattern) => match pattern.captures(source.as_str()) {
                Some(captures) => Some(captures),
                None => return Ok(None),
            },
        };
        let url = if let Some(to) = &self.to {
            let url = http_url(&to.expand(captures.as_ref())?)?;
            ensure!(
                source.scheme() == url.scheme(),
                "request override cannot change protocol"
            );
            Some(url)
        } else {
            None
        };
        let mut headers = BTreeMap::new();
        for (name, template) in &self.headers {
            let value = template
                .as_ref()
                .map(|template| {
                    let value = template.expand(captures.as_ref())?;
                    validate_header(&value)?;
                    Ok::<_, anyhow::Error>(value)
                })
                .transpose()?;
            headers.insert(name.clone(), value);
        }
        Ok(Some(Changes { url, headers }))
    }
}

fn authority(text: &str) -> Result<&str> {
    text.split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
        })
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .filter(|s| !s.is_empty() && !s.contains('@'))
        .ok_or_else(|| anyhow!("expected an absolute URL without credentials"))
}

fn http_url(text: &str) -> Result<Url> {
    authority(text)?;
    Url::parse(text)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.fragment().is_none()
                && !text.contains(['\\', ' '])
                && !text.chars().any(char::is_control)
        })
        .ok_or_else(|| {
            anyhow!("expected an absolute HTTP(S) URL without credentials, spaces or fragment")
        })
}

fn validate_header(text: &str) -> Result<()> {
    ensure!(
        text.bytes().all(|byte| matches!(byte, b'\t' | b' '..=b'~')),
        "header values must be printable ASCII or tabs"
    );
    Ok(())
}

// Resolve references during preflight: regex::Captures::expand silently drops typos.
struct Template(Vec<Part>);

enum Part {
    Text(String),
    Group(usize),
}

impl Template {
    fn parse(text: &str, matcher: &Matcher) -> Result<Self> {
        let Matcher::Pattern(pattern) = matcher else {
            return Ok(Self(vec![Part::Text(text.to_owned())]));
        };
        let mut parts = Vec::new();
        let mut rest = text;
        while let Some((prefix, after)) = rest.split_once('$') {
            parts.push(Part::Text(prefix.to_owned()));
            if let Some(tail) = after.strip_prefix('$') {
                parts.push(Part::Text("$".into()));
                rest = tail;
                continue;
            }
            let (name, tail) = if let Some(braced) = after.strip_prefix('{') {
                braced
                    .split_once('}')
                    .ok_or_else(|| anyhow!("unclosed capture reference"))?
            } else {
                after.split_at(
                    after
                        .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                        .unwrap_or(after.len()),
                )
            };
            let index = name
                .parse::<usize>()
                .ok()
                .filter(|i| *i < pattern.captures_len())
                .or_else(|| pattern.capture_names().position(|key| key == Some(name)))
                .ok_or_else(|| anyhow!("unknown capture reference; use $$ for a literal dollar"))?;
            parts.push(Part::Group(index));
            rest = tail;
        }
        parts.push(Part::Text(rest.to_owned()));
        Ok(Self(parts))
    }

    fn expand(&self, captures: Option<&Captures<'_>>) -> Result<String> {
        let mut output = String::new();
        for part in &self.0 {
            let text = match part {
                Part::Text(text) => text.as_str(),
                Part::Group(index) => captures
                    .and_then(|c| c.get(*index))
                    .map_or("", |m| m.as_str()),
            };
            // Repeated references to a page-controlled URL must not multiply without bound.
            ensure!(
                output.len() + text.len() <= 2 * 1024 * 1024,
                "request override expansion exceeds 2 MiB"
            );
            output.push_str(text);
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{WorkspaceConfig, resolve_config},
        types::{TestScenario, TestSuite},
    };
    use serde_json::json;

    #[test]
    fn cascade_replaces_whole_matchers_masks_and_clears_without_exposing_rules() {
        let workspace: WorkspaceConfig = serde_yaml::from_str(
            r#"
            requestOverrides:
              - from: https://EXAMPLE.com:443/a
                to: https://example.com/not-inherited
              - from: https://example.com/b
                headers: { X-Workspace: private }
              - from: https://example.com/c
                headers: { X-Workspace: private }
            "#,
        )
        .unwrap();
        let mut suite: TestSuite = serde_json::from_value(json!({
            "scenarios": [], "requestOverrides": [
                {"from":"https://example.com/b", "disabled":true},
                {"from":"https://example.com/d", "headers":{"Referer":null}}
            ]
        }))
        .unwrap();
        let mut scenario: TestScenario = serde_json::from_value(json!({
            "url":"about:blank", "requestOverrides":[
                {"from":"https://example.com/a", "headers":{"X-Scenario":"private"}},
                {"from":"https://example.com/.*", "regex":true, "to":"https://example.com/all"}
            ]
        }))
        .unwrap();
        let resolved = resolve_config(&workspace, &suite, &scenario);
        let rules = &resolved.request_overrides;
        assert_eq!(
            rules.iter().map(|r| r.from.as_str()).collect::<Vec<_>>(),
            [
                "https://example.com/a",
                "https://example.com/.*",
                "https://example.com/d",
                "https://example.com/c"
            ]
        );
        assert!(rules[0].to.is_none());
        assert_eq!(rules[2].headers["Referer"], None);
        assert!(
            !serde_json::to_string(&resolved)
                .unwrap()
                .contains("private")
        );
        suite.request_overrides = Some(vec![]);
        assert_eq!(
            resolve_config(&workspace, &suite, &scenario)
                .request_overrides
                .len(),
            2
        );
        scenario.request_overrides = Some(vec![]);
        assert!(
            resolve_config(&workspace, &suite, &scenario)
                .request_overrides
                .is_empty()
        );
    }

    #[test]
    fn full_url_regex_allows_trailing_extended_mode_comments() {
        let rule: RequestOverride = serde_yaml::from_str(
            r#"
from: |-
  (?x) https://cdn\.example/ (v\d+) \.css # versioned stylesheet
regex: true
to: https://cdn.example/archive/$1.css
"#,
        )
        .unwrap();
        let compiled = Rule::compile(&rule).unwrap();
        let run = |url| compiled.apply(&Url::parse(url).unwrap()).unwrap();
        assert_eq!(
            run("https://cdn.example/v2.css")
                .unwrap()
                .url
                .unwrap()
                .as_str(),
            "https://cdn.example/archive/v2.css"
        );
        assert!(run("https://cdn.example/v2.css?extra").is_none());
    }

    #[test]
    fn full_url_captures_expand_once_in_destination_and_headers() {
        let rule = Rule::compile(
            &serde_json::from_value(json!({
                "regex":true, "from":r"https://cdn\.example/(v\d+)/(?P<asset>[^?]+)\?x=(.+)",
                "to":"https://other.example/${asset}?v=$1&x=$3",
                "headers":{"Referer":"https://example.com/${1}/$$/${asset}", "X-Remove":null}
            }))
            .unwrap(),
        )
        .unwrap();
        let run = |url| rule.apply(&Url::parse(url).unwrap()).unwrap();
        assert!(run("https://other.example/https://cdn.example/v2/a.css?x=1").is_none());
        let got = run("https://cdn.example/v2/a$1.css?x=1").unwrap();
        assert_eq!(
            got.url.unwrap().as_str(),
            "https://other.example/a$1.css?v=v2&x=1"
        );
        assert_eq!(
            got.headers["referer"].as_deref(),
            Some("https://example.com/v2/$/a$1.css")
        );
        assert_eq!(got.headers["x-remove"], None);
        let exact = Rule::compile(
            &serde_json::from_value(json!({
                "from":"https://EXAMPLE.com:443", "headers":{"X-Text":"literal$1"}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            exact
                .apply(&Url::parse("https://example.com/?v").unwrap())
                .unwrap()
                .is_none()
        );
        let got = exact
            .apply(&Url::parse("https://example.com/").unwrap())
            .unwrap()
            .unwrap();
        assert!(got.url.is_none());
        assert_eq!(got.headers["x-text"].as_deref(), Some("literal$1"));
    }

    #[test]
    fn browser_generated_headers_allow_replacement_but_not_removal() {
        for name in ["UsEr-AgEnT", "accept-language"] {
            let mut rule: RequestOverride = serde_json::from_value(json!({
                "from":"https://example.com/", "headers":{(name):null}
            }))
            .unwrap();
            let error = validate("workspace", Some(std::slice::from_ref(&rule))).unwrap_err();
            assert!(error.to_string().contains("cannot be removed"));
            rule.headers
                .insert(name.to_owned(), Some("replacement".into()));
            validate("workspace", Some(&[rule])).unwrap();
        }
    }

    #[test]
    fn rejects_invalid_or_ambiguous_rules_without_echoing_values() {
        let mut invalid = vec![
            json!({}),
            json!({"disabled":true,"headers":{"X":"private"}}),
            json!({"to":"https://private@example.com/"}),
            json!({"to":"https://private/#fragment"}),
            json!({"to":"http://private/"}),
            json!({"to":"file:///private"}),
            json!({"regex":true,"from":"[private","to":"https://example.com/"}),
            json!({"regex":true,"from":"(.*)","to":"https://$1.example.com/"}),
            json!({"regex":true,"from":"(.*)","to":"https:$1://private/"}),
            json!({"regex":true,"from":"(.*)","to":"https://example.com/$2"}),
            json!({"regex":true,"from":"(.*)","headers":{"X":"${private}"}}),
            json!({"headers":{"X":"private\r\nBad: header"}}),
            json!({"headers":{"Referer":"private","REFERER":null}}),
        ];
        for key in [
            "Bad Name",
            "aUthorization",
            "Cookie",
            "Proxy-Authorization",
            "Host",
            "Content-Length",
            "Sec-Fetch-Site",
            "Origin",
        ] {
            invalid.push(json!({"headers":{(key):"private"}}));
        }
        for mut value in invalid {
            if value.get("from").is_none() {
                value["from"] = json!("https://example.com/");
            }
            let rule = serde_json::from_value(value).unwrap();
            let error = validate("workspace", Some(&[rule]))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("requestOverrides entry #1") && !error.contains("private"),
                "{error}"
            );
        }
        for bad in [
            r#"{"from":"https://example.com","header":{}}"#,
            r#"{"from":"https://example.com","headers":{"X":"a","X":"b"}}"#,
            r#"{"from":"https://example.com","headers":{"X":42}}"#,
        ] {
            assert!(serde_json::from_str::<RequestOverride>(bad).is_err());
        }
    }
}

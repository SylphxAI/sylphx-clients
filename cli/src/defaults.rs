//! Shared CLI failure types and linked-context defaults.

use serde_json::json;
use sylphx::{Client, Error};

use crate::context::{self, Link};
use crate::names;

#[derive(Debug)]
pub(crate) enum Failure {
    Usage(String),
    /// A local schema refusal, before any request can be submitted.
    Input(sylphx_resource_codec::problem::ApiError),
    /// A one-line reason on stderr, exit 1.
    Refused(String),
    Api(Error),
    /// The command ran to a verdict and printed its own report; the number is
    /// its exit status.
    Exit(u8),
}

impl From<String> for Failure {
    fn from(s: String) -> Self {
        Failure::Usage(s)
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Api(e)
    }
}

pub(crate) fn describe(e: &Error) -> String {
    match e {
        Error::Api {
            code,
            status,
            detail,
            request_id,
            retryable,
            ..
        } => {
            let mut s = format!("error: {} ({status}): {detail}", code.as_str());
            if *retryable {
                s.push_str(" [retryable]");
            }
            if let Some(id) = request_id {
                s.push_str(&format!("\nrequest id: {id}"));
            }
            s
        }
        other => format!("error: {other}"),
    }
}

/// Parses `.sylphx/project.json`-style patterns: how many `{collection}/{id}`
/// pairs a named pattern has below the root.
pub(crate) fn context_level(pattern: &str) -> Option<usize> {
    match pattern {
        "orgs/{org}" => Some(1),
        "orgs/{org}/projects/{project}" => Some(2),
        "orgs/{org}/projects/{project}/envs/{env}" => Some(3),
        _ => None,
    }
}

/// `(parent pattern, collection)` of a Resource pattern:
/// `orgs/{org}/…/databases/{database}` -> (`orgs/{org}/…`, `databases`).
pub(crate) fn split_pattern(pattern: &str) -> Option<(String, String)> {
    let segs: Vec<&str> = pattern.split('/').collect();
    if segs.len() < 4 {
        return None;
    }
    let collection = segs[segs.len() - 2].to_string();
    Some((segs[..segs.len() - 2].join("/"), collection))
}

/// Defaults: process override, nearest link, then credential scope completed
/// through public Access discovery/provisioning on first use.
pub(crate) struct Defaults<'c> {
    pub(crate) client: &'c Client,
    pub(crate) link: Option<Link>,
    pub(crate) org: Option<String>,
}

impl Defaults<'_> {
    pub(crate) async fn at(&mut self, pattern: &str) -> Result<String, Failure> {
        let level = context_level(pattern).ok_or_else(|| {
            Failure::Usage(format!("give the parent explicitly (it matches {pattern})"))
        })?;
        if self.link.is_none() {
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            self.link = Some(
                match context::default_link_for(&cwd, self.org.as_deref())
                    .map_err(Failure::Usage)?
                {
                    Some(l) => l,
                    None => {
                        let mine = Link::from_whoami(
                            &self.client.invoke("access.whoami", json!({})).await?,
                        );
                        if let Some(selected) = self.org.as_deref() {
                            let credentials = context::load_credentials();
                            let selected = context::selected_org(&credentials, Some(selected))
                                .map(|o| names::org_name(&o.id))
                                .unwrap_or_else(|| names::org_name(selected));
                            if selected != mine.org {
                                return Err(Failure::Usage(
                                    "--org does not match the signed-in credential".into(),
                                ));
                            }
                        }
                        mine
                    }
                },
            );
        }
        if self.link.as_ref().and_then(|l| l.at(level)).is_none() {
            let link = self.link.as_mut().expect("initialized above");
            names::complete(self.client, link, level).await?;
            // Do not rewrite a checkout belonging to another organization, or
            // persist a process-only override into it.
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            if std::env::var(context::ENV_VAR)
                .unwrap_or_default()
                .trim()
                .is_empty()
                && context::find_link(&cwd).is_none_or(|(_, existing)| existing.org == link.org)
            {
                if let Err(error) = context::write_link(&cwd, link) {
                    eprintln!(
                        "warning: could not persist default context: {error}; continuing with the resolved context"
                    );
                }
            }
        }
        let name = self
            .link
            .as_ref()
            .and_then(|l| l.at(level))
            .ok_or_else(|| {
                Failure::Usage(format!(
                    "no default for {pattern}: pass it explicitly or run `sylphx link --env …`"
                ))
            })?;
        names::resolve(self.client, name).await
    }

    /// A full name from a full name or a bare id below the default parent.
    pub(crate) async fn name(&mut self, value: &str, pattern: &str) -> Result<String, Failure> {
        if value.starts_with("orgs/") {
            // A full name may carry project and environment slugs.
            return names::resolve(self.client, value).await;
        }
        if value.contains('/') || !pattern.contains('/') {
            return Ok(value.to_string());
        }
        let (parent, collection) = split_pattern(pattern)
            .ok_or_else(|| Failure::Usage(format!("`{value}` must be a full name ({pattern})")))?;
        Ok(format!("{}/{collection}/{value}", self.at(&parent).await?))
    }
}

pub(crate) fn command_org(matches: &clap::ArgMatches) -> Option<&str> {
    if let Some((_, sub)) = matches.subcommand() {
        if let Some(org) = command_org(sub) {
            return Some(org);
        }
    }
    for id in matches.ids() {
        if let Some(values) = matches.get_raw(id.as_str()) {
            for value in values {
                if let Some(name) = value.to_str().filter(|v| v.starts_with("orgs/")) {
                    return Some(name);
                }
            }
        }
    }
    None
}

fn why_failure(f: Failure) -> String {
    match f {
        Failure::Usage(s) | Failure::Refused(s) => s,
        Failure::Input(e) => format!("{}: {}", e.code, e.detail),
        Failure::Api(e) => describe(&e),
        Failure::Exit(_) => "stopped".into(),
    }
}

pub(crate) async fn parent_env(
    client: &Client,
    arg: Option<&str>,
    org: Option<&str>,
) -> Result<String, String> {
    if let Some(v) = arg {
        let full = if v.starts_with("orgs/") {
            v.to_string()
        } else {
            let mut defaults = Defaults {
                client,
                link: None,
                org: org.map(str::to_string),
            };
            let project = defaults
                .at("orgs/{org}/projects/{project}")
                .await
                .map_err(why_failure)?;
            format!("{project}/envs/{v}")
        };
        return names::resolve(client, &full).await.map_err(why_failure);
    }
    let mut defaults = Defaults {
        client,
        link: None,
        org: org.map(str::to_string),
    };
    defaults
        .at("orgs/{org}/projects/{project}/envs/{env}")
        .await
        .map_err(why_failure)
}

//! Custom-domain setup plans for Studio deployments.
//!
//! This layer is deliberately separate from `deploy`: publishing a site and
//! pointing a domain at that site are different reviewed actions. The planner is
//! diff-first so the GUI can show what would change before any provider API call
//! mutates DNS.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainSetupRequest {
    pub domain: String,
    pub platform: String,
    #[serde(default)]
    pub domain_provider: Option<String>,
    #[serde(default)]
    pub site_name: String,
    #[serde(default)]
    pub target_url: String,
    #[serde(default)]
    pub mode: DomainHostMode,
    #[serde(default)]
    pub ipns_name: Option<String>,
    #[serde(default)]
    pub cid: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DomainHostMode {
    Apex,
    Www,
    #[default]
    ApexAndWww,
    Subdomain,
}

impl DomainHostMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "apex_www" | "apex_and_www" | "both" => Ok(Self::ApexAndWww),
            "apex" | "root" => Ok(Self::Apex),
            "www" => Ok(Self::Www),
            "subdomain" | "host" => Ok(Self::Subdomain),
            other => Err(format!("unsupported domain mode: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainProviderInfo {
    pub id: String,
    pub label: String,
    pub docs_url: String,
    pub credential_hint: String,
    pub automation_status: String,
    pub capabilities: DomainProviderCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainProviderCapabilities {
    pub can_register_domain: bool,
    pub can_list_domains: bool,
    pub can_read_nameservers: bool,
    pub can_update_nameservers: bool,
    pub can_read_dns_records: bool,
    pub can_create_dns_records: bool,
    pub can_update_dns_records: bool,
    pub can_delete_dns_records: bool,
    pub replaces_record_sets_on_update: bool,
    pub supports_idempotency_keys: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainSetupPlan {
    pub version: u16,
    pub plan_digest: String,
    pub domain: String,
    pub apex: String,
    pub requested_hosts: Vec<String>,
    pub platform: String,
    pub site_name: String,
    pub target_url: String,
    pub dns_provider: String,
    pub domain_provider: String,
    pub domain_provider_info: DomainProviderInfo,
    pub dns_zone_id: Option<String>,
    pub dns_zone_name: Option<String>,
    pub can_apply_dns: bool,
    pub can_apply_hosting: bool,
    pub hosting_actions: Vec<HostingAction>,
    pub dns_changes: Vec<DnsRecordChange>,
    pub registrar_actions: Vec<RegistrarAction>,
    pub warnings: Vec<DomainWarning>,
    pub manual_steps: Vec<ManualStep>,
}

impl DomainSetupPlan {
    pub fn compute_digest(&self) -> Result<String, String> {
        let mut clone = self.clone();
        clone.plan_digest.clear();
        let bytes = serde_json::to_vec(&clone)
            .map_err(|error| format!("serialize domain setup plan: {error}"))?;
        Ok(hex(&Sha256::digest(bytes)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostingAction {
    pub provider: String,
    pub action: String,
    pub host: String,
    pub description: String,
    pub auto_apply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrarAction {
    pub action: String,
    pub description: String,
    pub auto_apply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualStep {
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainWarning {
    pub code: String,
    pub severity: WarningSeverity,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningSeverity {
    Info,
    Warning,
    Blocker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordChange {
    pub zone: String,
    pub zone_id: Option<String>,
    pub name: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub content: String,
    pub ttl: Option<u32>,
    pub proxied: Option<bool>,
    pub action: ChangeAction,
    pub reason: String,
    pub conflicts: Vec<ExistingDnsRecord>,
    pub auto_apply: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeAction {
    Create,
    Update,
    Keep,
    Manual,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingDnsRecord {
    pub provider_id: Option<String>,
    pub name: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub content: String,
    pub ttl: Option<u32>,
    pub proxied: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudflareZone {
    pub id: String,
    pub name: String,
    pub status: String,
    pub name_servers: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CloudflareDomainState {
    pub zone: Option<CloudflareZone>,
    pub records: Vec<ExistingDnsRecord>,
    pub lookup_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainApplyResult {
    pub ok: bool,
    pub plan_digest: String,
    pub applied: Vec<AppliedDomainChange>,
    pub skipped: Vec<String>,
    pub manual_steps: Vec<ManualStep>,
    pub warnings: Vec<DomainWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedDomainChange {
    pub provider: String,
    pub action: String,
    pub host: String,
    pub message: String,
}

#[derive(Debug, Clone)]
struct DesiredRecord {
    name: String,
    record_type: String,
    content: String,
    ttl: Option<u32>,
    proxied: Option<bool>,
    reason: String,
    allow_dnslink_update: bool,
}

pub fn normalize_domain(input: &str) -> Result<String, String> {
    let mut value = input.trim().to_ascii_lowercase();
    if let Some(rest) = value.strip_prefix("https://") {
        value = rest.to_string();
    } else if let Some(rest) = value.strip_prefix("http://") {
        value = rest.to_string();
    }
    if let Some((host, _)) = value.split_once('/') {
        value = host.to_string();
    }
    value = value.trim_end_matches('.').to_string();
    if value.is_empty() || value.len() > 253 || value.contains('*') || value.contains(':') {
        return Err("domain must be a hostname, not a URL with a port or wildcard".to_string());
    }
    let labels: Vec<&str> = value.split('.').collect();
    if labels.len() < 2 {
        return Err("domain must include at least one dot".to_string());
    }
    for label in labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(format!("invalid domain label: {label}"));
        }
    }
    Ok(value)
}

pub fn domain_provider_catalog() -> Vec<DomainProviderInfo> {
    [
        "manual",
        "unstoppable",
        "godaddy",
        "route53",
        "cloudflare",
        "porkbun",
        "namecheap",
        "digitalocean",
    ]
    .into_iter()
    .map(domain_provider_info)
    .collect()
}

pub fn build_domain_setup_plan(
    request: DomainSetupRequest,
    cloudflare: Option<CloudflareDomainState>,
) -> Result<DomainSetupPlan, String> {
    let domain = normalize_domain(&request.domain)?;
    let platform = normalize_platform(&request.platform)?;
    let requested_hosts = requested_hosts(&domain, request.mode);
    let target_host = target_host(&request, &platform);
    let cloudflare = cloudflare.unwrap_or_default();
    let zone_name = cloudflare.zone.as_ref().map(|zone| zone.name.clone());
    let apex = zone_name.clone().unwrap_or_else(|| heuristic_apex(&domain));
    let domain_provider =
        normalize_domain_provider(request.domain_provider.as_deref(), &cloudflare)?;
    let domain_provider_info = domain_provider_info(&domain_provider);

    let mut plan = DomainSetupPlan {
        version: 1,
        plan_digest: String::new(),
        domain: domain.clone(),
        apex,
        requested_hosts,
        platform: platform.clone(),
        site_name: request.site_name.trim().to_string(),
        target_url: request.target_url.trim().to_string(),
        dns_provider: if cloudflare.zone.is_some() {
            "cloudflare".to_string()
        } else {
            "manual".to_string()
        },
        domain_provider: domain_provider.clone(),
        domain_provider_info,
        dns_zone_id: cloudflare.zone.as_ref().map(|zone| zone.id.clone()),
        dns_zone_name: zone_name,
        can_apply_dns: false,
        can_apply_hosting: false,
        hosting_actions: Vec::new(),
        dns_changes: Vec::new(),
        registrar_actions: vec![RegistrarAction {
            action: "verify_nameservers".to_string(),
            description: "Concierge can verify delegation, but registrar nameserver changes require a supported registrar connector or a manual registrar step.".to_string(),
            auto_apply: false,
        }],
        warnings: Vec::new(),
        manual_steps: Vec::new(),
    };

    if let Some(error) = &cloudflare.lookup_error {
        plan.warnings.push(DomainWarning {
            code: "cloudflare_lookup_failed".to_string(),
            severity: WarningSeverity::Warning,
            message: error.clone(),
        });
    }

    add_hosting_actions(&mut plan, &platform, &target_host);
    add_desired_dns_changes(&mut plan, &platform, &target_host, &request, &cloudflare);
    add_preservation_warnings(&mut plan, &cloudflare.records);
    add_domain_provider_guidance(&mut plan, &cloudflare);
    add_manual_steps(&mut plan, &platform);

    plan.can_apply_dns = plan
        .dns_changes
        .iter()
        .any(|change| change.auto_apply && change.zone_id.is_some());
    plan.can_apply_hosting = plan.hosting_actions.iter().any(|action| action.auto_apply);
    plan.plan_digest = plan.compute_digest()?;
    Ok(plan)
}

pub fn cloudflare_domain_state(token: &str, domain: &str) -> Result<CloudflareDomainState, String> {
    let domain = normalize_domain(domain)?;
    let Some(zone) = cloudflare_find_zone(token, &domain)? else {
        return Ok(CloudflareDomainState {
            zone: None,
            records: Vec::new(),
            lookup_error: None,
        });
    };
    let records = cloudflare_list_dns_records(token, &zone.id)?;
    Ok(CloudflareDomainState {
        zone: Some(zone),
        records,
        lookup_error: None,
    })
}

pub fn apply_domain_plan(
    creds: &crate::deploy::DeployCredentials,
    plan: &DomainSetupPlan,
) -> Result<DomainApplyResult, String> {
    let expected = plan.compute_digest()?;
    if expected != plan.plan_digest {
        return Err("domain setup plan digest does not match reviewed plan".to_string());
    }
    let mut result = DomainApplyResult {
        ok: true,
        plan_digest: plan.plan_digest.clone(),
        applied: Vec::new(),
        skipped: Vec::new(),
        manual_steps: plan.manual_steps.clone(),
        warnings: plan.warnings.clone(),
    };

    apply_hosting_actions(creds, plan, &mut result)?;
    apply_cloudflare_dns_changes(creds, plan, &mut result)?;
    Ok(result)
}

pub fn apply_cloudflare_plan(
    creds: &crate::deploy::CloudflareCreds,
    plan: &DomainSetupPlan,
) -> Result<DomainApplyResult, String> {
    let all_creds = crate::deploy::DeployCredentials {
        cloudflare: Some(creds.clone()),
        ..Default::default()
    };
    apply_domain_plan(&all_creds, plan)
}

fn apply_hosting_actions(
    creds: &crate::deploy::DeployCredentials,
    plan: &DomainSetupPlan,
    result: &mut DomainApplyResult,
) -> Result<(), String> {
    let auto_actions = plan
        .hosting_actions
        .iter()
        .filter(|action| action.auto_apply)
        .collect::<Vec<_>>();
    if auto_actions.is_empty() {
        for action in &plan.hosting_actions {
            result.skipped.push(format!(
                "{} for {} requires manual provider setup",
                action.action, action.host
            ));
        }
        return Ok(());
    }

    match plan.platform.as_str() {
        "cloudflare" => {
            let Some(cf) = creds.cloudflare.as_ref() else {
                skip_hosting_actions(&auto_actions, "Cloudflare account is not connected", result);
                return Ok(());
            };
            let token = cf.token.trim();
            if token.is_empty() {
                skip_hosting_actions(&auto_actions, "Cloudflare token is empty", result);
                return Ok(());
            }
            let account_id = if cf.account_id.trim().is_empty() {
                crate::deploy::cloudflare_list_account_id(token)?
            } else {
                cf.account_id.trim().to_string()
            };
            let project = cloudflare_project_for_plan(cf, plan);
            for action in auto_actions
                .iter()
                .filter(|action| action.provider == "cloudflare_pages")
            {
                cloudflare_pages_add_domain(token, &account_id, &project, &action.host)?;
                result.applied.push(AppliedDomainChange {
                    provider: "cloudflare_pages".to_string(),
                    action: action.action.clone(),
                    host: action.host.clone(),
                    message: "custom domain associated with the Pages project".to_string(),
                });
            }
        }
        "vercel" => {
            let Some(vercel) = creds.vercel.as_ref() else {
                skip_hosting_actions(&auto_actions, "Vercel account is not connected", result);
                return Ok(());
            };
            let project = vercel
                .project
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(|value| slug(value, "site"))
                .unwrap_or_else(|| slug(&plan.site_name, "site"));
            for action in auto_actions
                .iter()
                .filter(|action| action.provider == "vercel")
            {
                vercel_add_project_domain(vercel, &project, &action.host)?;
                result.applied.push(AppliedDomainChange {
                    provider: "vercel".to_string(),
                    action: action.action.clone(),
                    host: action.host.clone(),
                    message: "custom domain associated with the Vercel project".to_string(),
                });
            }
        }
        "netlify" => {
            let netlify_actions = auto_actions
                .iter()
                .filter(|action| action.provider == "netlify")
                .copied()
                .collect::<Vec<_>>();
            if netlify_actions.is_empty() {
                return Ok(());
            }
            let Some(netlify) = creds.netlify.as_ref() else {
                skip_hosting_actions(&netlify_actions, "Netlify account is not connected", result);
                return Ok(());
            };
            let primary = netlify_actions[0].host.clone();
            let aliases = netlify_actions
                .iter()
                .skip(1)
                .map(|action| action.host.clone())
                .collect::<Vec<_>>();
            netlify_set_site_domains(netlify, plan, &primary, &aliases)?;
            for action in netlify_actions {
                result.applied.push(AppliedDomainChange {
                    provider: "netlify".to_string(),
                    action: action.action.clone(),
                    host: action.host.clone(),
                    message: "custom domain associated with the Netlify site".to_string(),
                });
            }
        }
        "github" => {
            let Some(github) = creds.github.as_ref() else {
                skip_hosting_actions(&auto_actions, "GitHub account is not connected", result);
                return Ok(());
            };
            for action in auto_actions
                .iter()
                .filter(|action| action.provider == "github_pages")
            {
                github_pages_set_domain(github, &action.host)?;
                result.applied.push(AppliedDomainChange {
                    provider: "github_pages".to_string(),
                    action: action.action.clone(),
                    host: action.host.clone(),
                    message: "custom domain configured for GitHub Pages".to_string(),
                });
            }
        }
        "firebase" => {
            let Some(firebase) = creds.firebase.as_ref() else {
                skip_hosting_actions(&auto_actions, "Firebase account is not connected", result);
                return Ok(());
            };
            let Some(token) = firebase
                .access_token
                .as_deref()
                .filter(|token| !token.trim().is_empty())
            else {
                skip_hosting_actions(
                    &auto_actions,
                    "Firebase custom-domain apply needs an OAuth access token; service-account domain setup is manual for now",
                    result,
                );
                return Ok(());
            };
            let site = if firebase.site_id.trim().is_empty() {
                crate::deploy::firebase_default_site(token)?
            } else {
                firebase.site_id.trim().to_string()
            };
            for action in auto_actions
                .iter()
                .filter(|action| action.provider == "firebase")
            {
                firebase_create_custom_domain(token, &site, &action.host)?;
                result.applied.push(AppliedDomainChange {
                    provider: "firebase".to_string(),
                    action: action.action.clone(),
                    host: action.host.clone(),
                    message: "Firebase custom-domain setup started".to_string(),
                });
            }
        }
        _ => skip_hosting_actions(
            &auto_actions,
            "this hosting provider does not have an apply adapter",
            result,
        ),
    }
    Ok(())
}

fn apply_cloudflare_dns_changes(
    creds: &crate::deploy::DeployCredentials,
    plan: &DomainSetupPlan,
    result: &mut DomainApplyResult,
) -> Result<(), String> {
    let needs_cloudflare = plan.dns_changes.iter().any(|change| {
        change.auto_apply
            && change.zone_id.is_some()
            && matches!(change.action, ChangeAction::Create | ChangeAction::Update)
    });
    let token = if needs_cloudflare {
        let cf = creds.cloudflare.as_ref().ok_or_else(|| {
            "connect Cloudflare with DNS edit access before applying DNS changes".to_string()
        })?;
        let token = cf.token.trim();
        if token.is_empty() {
            return Err("Cloudflare token is empty".to_string());
        }
        Some(token)
    } else {
        None
    };

    for change in &plan.dns_changes {
        if !change.auto_apply {
            result.skipped.push(format!(
                "{} {} {} requires manual review",
                change.record_type, change.name, change.content
            ));
            continue;
        }
        let Some(zone_id) = change.zone_id.as_deref() else {
            result
                .skipped
                .push(format!("{} has no connected DNS zone", change.name));
            continue;
        };
        let token = token.ok_or_else(|| {
            "connect Cloudflare with DNS edit access before applying DNS changes".to_string()
        })?;
        match change.action {
            ChangeAction::Create => {
                cloudflare_create_dns_record(token, zone_id, change)?;
                result.applied.push(AppliedDomainChange {
                    provider: "cloudflare_dns".to_string(),
                    action: "create_record".to_string(),
                    host: change.name.clone(),
                    message: format!("created {} record", change.record_type),
                });
            }
            ChangeAction::Update => {
                let record_id = change
                    .conflicts
                    .first()
                    .and_then(|record| record.provider_id.as_deref())
                    .ok_or_else(|| {
                        format!("{} update has no Cloudflare DNS record id", change.name)
                    })?;
                cloudflare_update_dns_record(token, zone_id, record_id, change)?;
                result.applied.push(AppliedDomainChange {
                    provider: "cloudflare_dns".to_string(),
                    action: "update_record".to_string(),
                    host: change.name.clone(),
                    message: format!("updated {} record", change.record_type),
                });
            }
            ChangeAction::Keep => result.skipped.push(format!(
                "{} {} already matches",
                change.record_type, change.name
            )),
            ChangeAction::Manual | ChangeAction::Conflict => result.skipped.push(format!(
                "{} {} is not safe to apply automatically",
                change.record_type, change.name
            )),
        }
    }
    Ok(())
}

fn skip_hosting_actions(actions: &[&HostingAction], reason: &str, result: &mut DomainApplyResult) {
    for action in actions {
        result.skipped.push(format!(
            "{} for {} skipped: {reason}",
            action.action, action.host
        ));
    }
}

fn vercel_add_project_domain(
    creds: &crate::deploy::VercelCreds,
    project: &str,
    host: &str,
) -> Result<(), String> {
    let token = creds.token.trim();
    if token.is_empty() {
        return Err("Vercel token is empty".to_string());
    }
    let api = provider_api_base("CONCIERGE_DOMAIN_VERCEL_BASE", "https://api.vercel.com");
    let mut url = format!("{api}/v10/projects/{}/domains", urlencode(project));
    if let Some(team) = creds
        .team_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        url.push_str("?teamId=");
        url.push_str(&urlencode(team));
    }
    provider_ok_or_already(
        http_client()
            .post(url)
            .bearer_auth(token)
            .json(&serde_json::json!({ "name": host })),
        "vercel add project domain",
    )?;
    Ok(())
}

fn netlify_set_site_domains(
    creds: &crate::deploy::NetlifyCreds,
    plan: &DomainSetupPlan,
    primary: &str,
    aliases: &[String],
) -> Result<(), String> {
    let token = creds.token.trim();
    if token.is_empty() {
        return Err("Netlify token is empty".to_string());
    }
    let api = provider_api_base("CONCIERGE_DOMAIN_NETLIFY_BASE", "https://api.netlify.com");
    let site_ref = netlify_site_ref(creds, plan, &api)?;
    let mut body = serde_json::json!({ "custom_domain": primary });
    if !aliases.is_empty() {
        body["domain_aliases"] = serde_json::Value::Array(
            aliases
                .iter()
                .cloned()
                .map(serde_json::Value::String)
                .collect(),
        );
    }
    provider_ok_or_already(
        http_client()
            .patch(format!("{api}/api/v1/sites/{}", urlencode(&site_ref)))
            .bearer_auth(token)
            .json(&body),
        "netlify set custom domain",
    )?;
    Ok(())
}

fn netlify_site_ref(
    creds: &crate::deploy::NetlifyCreds,
    plan: &DomainSetupPlan,
    api: &str,
) -> Result<String, String> {
    if let Some(site_id) = creds
        .site_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(site_id.trim().to_string());
    }
    let expected_name = host_from_url(&plan.target_url)
        .and_then(|host| host.strip_suffix(".netlify.app").map(str::to_string))
        .unwrap_or_else(|| slug(&plan.site_name, "site"));
    let value = provider_json(
        http_client()
            .get(format!("{api}/api/v1/sites?filter=all"))
            .bearer_auth(creds.token.trim()),
        "netlify list sites",
    )?;
    let sites = value
        .as_array()
        .ok_or_else(|| "netlify list sites: response was not an array".to_string())?;
    for site in sites {
        let name_matches = site
            .get("name")
            .and_then(|value| value.as_str())
            .map(|name| name.eq_ignore_ascii_case(&expected_name))
            .unwrap_or(false);
        let host_matches = site
            .get("ssl_url")
            .or_else(|| site.get("url"))
            .and_then(|value| value.as_str())
            .and_then(host_from_url)
            .map(|host| host.eq_ignore_ascii_case(&format!("{expected_name}.netlify.app")))
            .unwrap_or(false);
        if name_matches || host_matches {
            return site
                .get("id")
                .and_then(|value| value.as_str())
                .map(str::to_string)
                .ok_or_else(|| "netlify matching site had no id".to_string());
        }
    }
    Err(format!(
        "Netlify site id is not configured and no site named {expected_name} was found"
    ))
}

fn github_pages_set_domain(creds: &crate::deploy::GithubCreds, host: &str) -> Result<(), String> {
    let token = creds.token.trim();
    if token.is_empty() {
        return Err("GitHub token is empty".to_string());
    }
    let api = provider_api_base("CONCIERGE_DOMAIN_GITHUB_BASE", "https://api.github.com");
    provider_json(
        http_client()
            .put(format!(
                "{api}/repos/{}/{}/pages",
                urlencode(&creds.owner),
                urlencode(&creds.repo)
            ))
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({ "cname": host })),
        "github pages custom domain",
    )?;
    Ok(())
}

fn firebase_create_custom_domain(token: &str, site: &str, host: &str) -> Result<(), String> {
    let api = provider_api_base(
        "CONCIERGE_DOMAIN_FIREBASE_BASE",
        "https://firebasehosting.googleapis.com",
    );
    provider_ok_or_already(
        http_client()
            .post(format!(
                "{api}/v1beta1/sites/{}/customDomains?customDomainId={}",
                urlencode(site),
                urlencode(host)
            ))
            .bearer_auth(token.trim())
            .json(&serde_json::json!({})),
        "firebase create custom domain",
    )?;
    Ok(())
}

fn provider_json(
    rb: reqwest::blocking::RequestBuilder,
    what: &str,
) -> Result<serde_json::Value, String> {
    let resp = rb.send().map_err(|error| format!("{what}: {error}"))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "{what}: HTTP {} - {}",
            status.as_u16(),
            clip(&text)
        ));
    }
    if text.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(&text).map_err(|error| format!("{what}: invalid JSON: {error}"))
}

fn provider_ok_or_already(
    rb: reqwest::blocking::RequestBuilder,
    what: &str,
) -> Result<serde_json::Value, String> {
    let resp = rb.send().map_err(|error| format!("{what}: {error}"))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if status.is_success() {
        if text.trim().is_empty() {
            return Ok(serde_json::json!({}));
        }
        return serde_json::from_str(&text)
            .map_err(|error| format!("{what}: invalid JSON: {error}"));
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("already") || lower.contains("exists") || lower.contains("duplicate") {
        return Ok(serde_json::json!({}));
    }
    Err(format!(
        "{what}: HTTP {} - {}",
        status.as_u16(),
        clip(&text)
    ))
}

#[cfg(test)]
fn provider_api_base(env_key: &str, default: &str) -> String {
    std::env::var(env_key).unwrap_or_else(|_| default.to_string())
}

#[cfg(not(test))]
fn provider_api_base(_env_key: &str, default: &str) -> String {
    default.to_string()
}

fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn add_hosting_actions(plan: &mut DomainSetupPlan, platform: &str, target_host: &str) {
    match platform {
        "cloudflare" => {
            for host in &plan.requested_hosts {
                plan.hosting_actions.push(HostingAction {
                    provider: "cloudflare_pages".to_string(),
                    action: "add_custom_domain".to_string(),
                    host: host.clone(),
                    description: format!(
                        "Associate {host} with the Cloudflare Pages project before DNS verification."
                    ),
                    auto_apply: true,
                });
            }
        }
        "vercel" => {
            for host in &plan.requested_hosts {
                plan.hosting_actions.push(HostingAction {
                    provider: "vercel".to_string(),
                    action: "add_project_domain".to_string(),
                    host: host.clone(),
                    description:
                        "Add this host to the Vercel project and fetch any verification challenge."
                            .to_string(),
                    auto_apply: true,
                });
            }
        }
        "netlify" => {
            for host in &plan.requested_hosts {
                plan.hosting_actions.push(HostingAction {
                    provider: "netlify".to_string(),
                    action: "add_site_domain".to_string(),
                    host: host.clone(),
                    description: "Add this host to the Netlify site before pointing DNS."
                        .to_string(),
                    auto_apply: true,
                });
            }
        }
        "firebase" => {
            for host in &plan.requested_hosts {
                plan.hosting_actions.push(HostingAction {
                    provider: "firebase".to_string(),
                    action: "create_custom_domain_setup".to_string(),
                    host: host.clone(),
                    description: "Start Firebase Hosting custom-domain setup and use the returned TXT/A/AAAA records.".to_string(),
                    auto_apply: true,
                });
            }
        }
        "github" => {
            for (index, host) in plan.requested_hosts.iter().enumerate() {
                plan.hosting_actions.push(HostingAction {
                    provider: "github_pages".to_string(),
                    action: "set_custom_domain".to_string(),
                    host: host.clone(),
                    description: "Configure the GitHub Pages custom domain and CNAME file before DNS points at GitHub.".to_string(),
                    auto_apply: index == 0,
                });
            }
        }
        "ipfs" => {
            plan.hosting_actions.push(HostingAction {
                provider: "ipfs".to_string(),
                action: "publish_ipns_or_cid".to_string(),
                host: target_host.to_string(),
                description: "Publish the site to IPNS or IPFS, then expose it with DNSLink."
                    .to_string(),
                auto_apply: false,
            });
        }
        _ => {}
    }
}

fn add_desired_dns_changes(
    plan: &mut DomainSetupPlan,
    platform: &str,
    target_host: &str,
    request: &DomainSetupRequest,
    cloudflare: &CloudflareDomainState,
) {
    let mut desired = Vec::new();
    match platform {
        "cloudflare" => {
            for host in &plan.requested_hosts {
                desired.push(DesiredRecord {
                    name: host.clone(),
                    record_type: "CNAME".to_string(),
                    content: target_host.to_string(),
                    ttl: None,
                    proxied: Some(true),
                    reason: "Point the host at the Cloudflare Pages deployment.".to_string(),
                    allow_dnslink_update: false,
                });
            }
        }
        "vercel" => {
            for host in &plan.requested_hosts {
                if host == &plan.apex {
                    desired.push(DesiredRecord {
                        name: host.clone(),
                        record_type: "A".to_string(),
                        content: "76.76.21.21".to_string(),
                        ttl: None,
                        proxied: None,
                        reason: "Point the apex at Vercel's current apex target.".to_string(),
                        allow_dnslink_update: false,
                    });
                } else {
                    desired.push(DesiredRecord {
                        name: host.clone(),
                        record_type: "CNAME".to_string(),
                        content: "cname.vercel-dns.com".to_string(),
                        ttl: None,
                        proxied: None,
                        reason: "Point the subdomain at Vercel's CNAME target.".to_string(),
                        allow_dnslink_update: false,
                    });
                }
            }
        }
        "github" => {
            for host in &plan.requested_hosts {
                if host == &plan.apex {
                    for ip in [
                        "185.199.108.153",
                        "185.199.109.153",
                        "185.199.110.153",
                        "185.199.111.153",
                    ] {
                        desired.push(DesiredRecord {
                            name: host.clone(),
                            record_type: "A".to_string(),
                            content: ip.to_string(),
                            ttl: None,
                            proxied: None,
                            reason: "Point the apex at GitHub Pages.".to_string(),
                            allow_dnslink_update: false,
                        });
                    }
                    for ip in [
                        "2606:50c0:8000::153",
                        "2606:50c0:8001::153",
                        "2606:50c0:8002::153",
                        "2606:50c0:8003::153",
                    ] {
                        desired.push(DesiredRecord {
                            name: host.clone(),
                            record_type: "AAAA".to_string(),
                            content: ip.to_string(),
                            ttl: None,
                            proxied: None,
                            reason: "Point the apex at GitHub Pages IPv6.".to_string(),
                            allow_dnslink_update: false,
                        });
                    }
                } else {
                    desired.push(DesiredRecord {
                        name: host.clone(),
                        record_type: "CNAME".to_string(),
                        content: target_host.to_string(),
                        ttl: None,
                        proxied: None,
                        reason: "Point the subdomain at the GitHub Pages host.".to_string(),
                        allow_dnslink_update: false,
                    });
                }
            }
        }
        "netlify" => {
            for host in &plan.requested_hosts {
                if host == &plan.apex {
                    plan.manual_steps.push(ManualStep {
                        title: format!("Check current Netlify apex records for {host}"),
                        detail: "Netlify apex targets can change. Concierge should fetch the current recommendation from Netlify before creating apex A records.".to_string(),
                    });
                } else {
                    desired.push(DesiredRecord {
                        name: host.clone(),
                        record_type: "CNAME".to_string(),
                        content: target_host.to_string(),
                        ttl: None,
                        proxied: None,
                        reason: "Point the subdomain at the Netlify site host.".to_string(),
                        allow_dnslink_update: false,
                    });
                }
            }
        }
        "firebase" => {
            plan.manual_steps.push(ManualStep {
                title: "Fetch Firebase custom-domain challenges".to_string(),
                detail: "Firebase returns domain-specific TXT and A/AAAA records during custom-domain setup; apply those returned records rather than hardcoding targets.".to_string(),
            });
        }
        "ipfs" => {
            let target = request
                .ipns_name
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(|ipns| format!("dnslink=/ipns/{}", ipns.trim()))
                .or_else(|| {
                    request
                        .cid
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                        .map(|cid| format!("dnslink=/ipfs/{}", cid.trim()))
                });
            if let Some(content) = target {
                for host in &plan.requested_hosts {
                    desired.push(DesiredRecord {
                        name: format!("_dnslink.{host}"),
                        record_type: "TXT".to_string(),
                        content: content.clone(),
                        ttl: Some(300),
                        proxied: None,
                        reason: "Expose the IPNS/IPFS site through DNSLink.".to_string(),
                        allow_dnslink_update: true,
                    });
                }
            } else {
                plan.manual_steps.push(ManualStep {
                    title: "Publish to IPNS before DNSLink".to_string(),
                    detail: "DNSLink needs an IPNS name or IPFS CID, so publish the site first and then regenerate this domain plan.".to_string(),
                });
            }
        }
        _ => {}
    }

    for desired in desired {
        plan.dns_changes
            .push(diff_desired_record(&desired, cloudflare, &plan.apex));
    }
}

fn diff_desired_record(
    desired: &DesiredRecord,
    cloudflare: &CloudflareDomainState,
    fallback_zone: &str,
) -> DnsRecordChange {
    let zone = cloudflare
        .zone
        .as_ref()
        .map(|zone| zone.name.clone())
        .unwrap_or_else(|| fallback_zone.to_string());
    let zone_id = cloudflare.zone.as_ref().map(|zone| zone.id.clone());
    let same_name: Vec<ExistingDnsRecord> = cloudflare
        .records
        .iter()
        .filter(|record| record.name.eq_ignore_ascii_case(&desired.name))
        .cloned()
        .collect();
    let same_type: Vec<ExistingDnsRecord> = same_name
        .iter()
        .filter(|record| {
            record
                .record_type
                .eq_ignore_ascii_case(&desired.record_type)
        })
        .cloned()
        .collect();

    if same_type
        .iter()
        .any(|record| record.content.eq_ignore_ascii_case(&desired.content))
    {
        return DnsRecordChange {
            zone,
            zone_id,
            name: desired.name.clone(),
            record_type: desired.record_type.clone(),
            content: desired.content.clone(),
            ttl: desired.ttl,
            proxied: desired.proxied,
            action: ChangeAction::Keep,
            reason: desired.reason.clone(),
            conflicts: Vec::new(),
            auto_apply: false,
        };
    }

    if zone_id.is_none() {
        return DnsRecordChange {
            zone,
            zone_id,
            name: desired.name.clone(),
            record_type: desired.record_type.clone(),
            content: desired.content.clone(),
            ttl: desired.ttl,
            proxied: desired.proxied,
            action: ChangeAction::Manual,
            reason: desired.reason.clone(),
            conflicts: same_name,
            auto_apply: false,
        };
    }

    if desired.allow_dnslink_update {
        if let Some(existing) = same_type
            .iter()
            .find(|record| record.content.trim_matches('"').starts_with("dnslink="))
            .cloned()
        {
            return DnsRecordChange {
                zone,
                zone_id,
                name: desired.name.clone(),
                record_type: desired.record_type.clone(),
                content: desired.content.clone(),
                ttl: desired.ttl,
                proxied: desired.proxied,
                action: ChangeAction::Update,
                reason: desired.reason.clone(),
                conflicts: vec![existing],
                auto_apply: true,
            };
        }
    }

    let conflict = if desired.record_type == "CNAME" {
        !same_name.is_empty()
    } else if desired.record_type == "TXT" {
        false
    } else {
        !same_type.is_empty() || same_name.iter().any(|record| record.record_type == "CNAME")
    };
    if conflict {
        DnsRecordChange {
            zone,
            zone_id,
            name: desired.name.clone(),
            record_type: desired.record_type.clone(),
            content: desired.content.clone(),
            ttl: desired.ttl,
            proxied: desired.proxied,
            action: ChangeAction::Conflict,
            reason: desired.reason.clone(),
            conflicts: same_name,
            auto_apply: false,
        }
    } else {
        DnsRecordChange {
            zone,
            zone_id,
            name: desired.name.clone(),
            record_type: desired.record_type.clone(),
            content: desired.content.clone(),
            ttl: desired.ttl,
            proxied: desired.proxied,
            action: ChangeAction::Create,
            reason: desired.reason.clone(),
            conflicts: Vec::new(),
            auto_apply: true,
        }
    }
}

fn add_preservation_warnings(plan: &mut DomainSetupPlan, records: &[ExistingDnsRecord]) {
    if records
        .iter()
        .any(|record| record.record_type.eq_ignore_ascii_case("MX"))
    {
        plan.warnings.push(DomainWarning {
            code: "mail_records_preserved".to_string(),
            severity: WarningSeverity::Info,
            message:
                "Existing MX records were detected and will not be removed by domain automation."
                    .to_string(),
        });
    }
    if records.iter().any(|record| {
        record.record_type.eq_ignore_ascii_case("TXT")
            && !record.content.trim_matches('"').starts_with("dnslink=")
    }) {
        plan.warnings.push(DomainWarning {
            code: "txt_records_preserved".to_string(),
            severity: WarningSeverity::Info,
            message: "Existing TXT records were detected and will be preserved unless a later reviewed step explicitly replaces them.".to_string(),
        });
    }
    if records
        .iter()
        .any(|record| record.record_type.eq_ignore_ascii_case("CAA"))
    {
        plan.warnings.push(DomainWarning {
            code: "caa_may_affect_tls".to_string(),
            severity: WarningSeverity::Warning,
            message: "CAA records can affect certificate issuance for the hosting platform. Review them if HTTPS validation stalls.".to_string(),
        });
    }
}

fn add_domain_provider_guidance(plan: &mut DomainSetupPlan, cloudflare: &CloudflareDomainState) {
    let provider = plan.domain_provider_info.clone();
    if plan.domain_provider == "cloudflare" && cloudflare.zone.is_some() {
        plan.manual_steps.push(ManualStep {
            title: "Cloudflare DNS is connected".to_string(),
            detail: "Concierge can review and apply safe Cloudflare DNS record changes for this zone. Registrar/domain purchase settings still stay outside the free publish flow.".to_string(),
        });
    } else if plan.domain_provider == "cloudflare" {
        plan.manual_steps.push(ManualStep {
            title: "Connect Cloudflare DNS or copy records manually".to_string(),
            detail: "If this domain uses Cloudflare, connect a Cloudflare token with zone read and DNS edit access, then regenerate the plan. Otherwise copy the listed DNS records into Cloudflare manually.".to_string(),
        });
    } else {
        plan.manual_steps.push(ManualStep {
            title: format!("Open {} DNS settings", provider.label),
            detail: provider_instruction(&plan.domain_provider, &plan.domain, &plan.apex),
        });
    }

    if provider.capabilities.can_update_nameservers {
        plan.registrar_actions.push(RegistrarAction {
            action: format!("review_{}_nameservers", provider.id),
            description: format!(
                "{} may support nameserver changes by API after a provider connector is configured. Nameserver replacement should be reviewed separately because it moves the domain's authoritative DNS.",
                provider.label
            ),
            auto_apply: false,
        });
    }
    if provider.capabilities.replaces_record_sets_on_update {
        plan.warnings.push(DomainWarning {
            code: "provider_replaces_record_sets".to_string(),
            severity: WarningSeverity::Warning,
            message: format!(
                "{} DNS updates can replace host-record sets. Concierge must fetch and merge existing records before any automated write so email and verification records are not lost.",
                provider.label
            ),
        });
    }
    if plan.domain_provider == "unstoppable" {
        plan.warnings.push(DomainWarning {
            code: "unstoppable_dual_track".to_string(),
            severity: WarningSeverity::Info,
            message: "Unstoppable Domains should support both tracks in Concierge: standard DNS/HTTPS records for ordinary browsers and web3/IPFS records for Brave, IPFS, and onchain-style resolution.".to_string(),
        });
    }
    if plan.domain_provider != "manual" && !provider.capabilities.can_create_dns_records {
        plan.warnings.push(DomainWarning {
            code: "provider_manual_only".to_string(),
            severity: WarningSeverity::Info,
            message: format!(
                "{} is currently instruction-only in Concierge. The plan shows the exact records to copy.",
                provider.label
            ),
        });
    }
}

fn add_manual_steps(plan: &mut DomainSetupPlan, platform: &str) {
    if plan.dns_provider == "manual" {
        plan.manual_steps.push(ManualStep {
            title: "Connect a DNS provider or copy records manually".to_string(),
            detail: format!(
                "Concierge could not find an authorized DNS zone for this domain. Connect a supported DNS provider or copy the listed records into {}.",
                plan.domain_provider_info.label
            ),
        });
    }
    if platform == "ipfs" {
        plan.manual_steps.push(ManualStep {
            title: "Verify DNSLink gateway support".to_string(),
            detail: "DNSLink is decentralized DNS metadata. Browser support depends on the gateway, browser, or IPFS node the visitor uses.".to_string(),
        });
    } else {
        plan.manual_steps.push(ManualStep {
            title: "Watch provider validation status".to_string(),
            detail: "After Concierge starts the hosting-provider association and DNS is set, the provider may still need time to validate ownership and issue TLS.".to_string(),
        });
    }
    plan.manual_steps.push(ManualStep {
        title: "Registrar nameserver changes remain separate".to_string(),
        detail: "If the domain is not delegated to the connected DNS provider, change nameservers at the registrar or add a supported registrar connector.".to_string(),
    });
}

fn requested_hosts(domain: &str, mode: DomainHostMode) -> Vec<String> {
    match mode {
        DomainHostMode::Apex => vec![domain.to_string()],
        DomainHostMode::Www => {
            if domain.starts_with("www.") {
                vec![domain.to_string()]
            } else {
                vec![format!("www.{domain}")]
            }
        }
        DomainHostMode::ApexAndWww => {
            if domain.starts_with("www.") {
                vec![
                    domain.trim_start_matches("www.").to_string(),
                    domain.to_string(),
                ]
            } else {
                vec![domain.to_string(), format!("www.{domain}")]
            }
        }
        DomainHostMode::Subdomain => vec![domain.to_string()],
    }
}

fn normalize_platform(input: &str) -> Result<String, String> {
    match input.trim().to_ascii_lowercase().as_str() {
        "ipfs" | "ipns" => Ok("ipfs".to_string()),
        "github" | "github_pages" | "github-pages" => Ok("github".to_string()),
        "netlify" => Ok("netlify".to_string()),
        "vercel" => Ok("vercel".to_string()),
        "cloudflare" | "cloudflare_pages" | "cloudflare-pages" => Ok("cloudflare".to_string()),
        "firebase" | "firebase_hosting" | "firebase-hosting" => Ok("firebase".to_string()),
        other => Err(format!("unsupported domain platform: {other}")),
    }
}

fn normalize_domain_provider(
    input: Option<&str>,
    cloudflare: &CloudflareDomainState,
) -> Result<String, String> {
    let value = input.unwrap_or("auto").trim().to_ascii_lowercase();
    let value = value.replace([' ', '-'], "_");
    match value.as_str() {
        "" | "auto" => {
            if cloudflare.zone.is_some() {
                Ok("cloudflare".to_string())
            } else {
                Ok("manual".to_string())
            }
        }
        "manual" | "other" | "unknown" => Ok("manual".to_string()),
        "cloudflare" | "cloudflare_dns" | "cloudflare_registrar" => Ok("cloudflare".to_string()),
        "porkbun" => Ok("porkbun".to_string()),
        "godaddy" | "go_daddy" => Ok("godaddy".to_string()),
        "namecheap" => Ok("namecheap".to_string()),
        "route53" | "aws" | "aws_route53" | "aws_route_53" | "route_53" => {
            Ok("route53".to_string())
        }
        "digitalocean" | "digital_ocean" => Ok("digitalocean".to_string()),
        "unstoppable" | "unstoppable_domains" => Ok("unstoppable".to_string()),
        other => Err(format!("unsupported domain provider: {other}")),
    }
}

fn domain_provider_info(id: &str) -> DomainProviderInfo {
    match id {
        "cloudflare" => provider_info(
            "cloudflare",
            "Cloudflare DNS",
            "https://developers.cloudflare.com/api/resources/dns/subresources/records/",
            "Connect a Cloudflare API token with zone read and DNS edit access.",
            "dns_apply_available",
            provider_caps(false, true, true, false, true, true, true, true, false, false),
        ),
        "porkbun" => provider_info(
            "porkbun",
            "Porkbun",
            "https://porkbun.com/api/json/v3/documentation",
            "Connect Porkbun API credentials for DNS automation in a later adapter phase.",
            "catalog_manual_now",
            provider_caps(true, true, true, false, true, true, true, true, false, false),
        ),
        "godaddy" => provider_info(
            "godaddy",
            "GoDaddy",
            "https://developer.godaddy.com/doc/endpoint/domains",
            "Connect a GoDaddy API key and secret for DNS/nameserver automation in a later adapter phase.",
            "catalog_manual_now",
            provider_caps(true, true, true, true, true, true, true, true, false, false),
        ),
        "namecheap" => provider_info(
            "namecheap",
            "Namecheap",
            "https://www.namecheap.com/support/api/methods/domains-dns/",
            "Connect Namecheap API credentials after host-record merge safety is implemented.",
            "catalog_manual_now",
            provider_caps(true, true, true, true, true, true, true, true, true, false),
        ),
        "route53" => provider_info(
            "route53",
            "AWS Route 53",
            "https://docs.aws.amazon.com/Route53/latest/APIReference/",
            "Connect AWS credentials scoped to Route 53 hosted zones and Route 53 Domains where needed.",
            "catalog_manual_now",
            provider_caps(true, true, true, true, true, true, true, true, false, true),
        ),
        "digitalocean" => provider_info(
            "digitalocean",
            "DigitalOcean DNS",
            "https://docs.digitalocean.com/reference/api/api-reference/#tag/Domain-Records",
            "Connect a DigitalOcean API token scoped to domain records in a later adapter phase.",
            "catalog_manual_now",
            provider_caps(false, true, false, false, true, true, true, true, false, false),
        ),
        "unstoppable" => provider_info(
            "unstoppable",
            "Unstoppable Domains",
            "https://docs.unstoppabledomains.com/",
            "Connect Unstoppable Domains API access for standard DNS records plus web3/IPFS records.",
            "catalog_manual_now",
            provider_caps(true, true, true, true, true, true, true, true, false, false),
        ),
        _ => provider_info(
            "manual",
            "Other DNS provider",
            "",
            "No account connection needed. Concierge renders copy/paste DNS instructions.",
            "manual_instructions",
            provider_caps(false, false, false, false, false, false, false, false, false, false),
        ),
    }
}

fn provider_info(
    id: &str,
    label: &str,
    docs_url: &str,
    credential_hint: &str,
    automation_status: &str,
    capabilities: DomainProviderCapabilities,
) -> DomainProviderInfo {
    DomainProviderInfo {
        id: id.to_string(),
        label: label.to_string(),
        docs_url: docs_url.to_string(),
        credential_hint: credential_hint.to_string(),
        automation_status: automation_status.to_string(),
        capabilities,
    }
}

#[allow(clippy::too_many_arguments)]
fn provider_caps(
    can_register_domain: bool,
    can_list_domains: bool,
    can_read_nameservers: bool,
    can_update_nameservers: bool,
    can_read_dns_records: bool,
    can_create_dns_records: bool,
    can_update_dns_records: bool,
    can_delete_dns_records: bool,
    replaces_record_sets_on_update: bool,
    supports_idempotency_keys: bool,
) -> DomainProviderCapabilities {
    DomainProviderCapabilities {
        can_register_domain,
        can_list_domains,
        can_read_nameservers,
        can_update_nameservers,
        can_read_dns_records,
        can_create_dns_records,
        can_update_dns_records,
        can_delete_dns_records,
        replaces_record_sets_on_update,
        supports_idempotency_keys,
    }
}

fn provider_instruction(provider: &str, domain: &str, apex: &str) -> String {
    match provider {
        "porkbun" => format!(
            "In Porkbun, open Domain Management for {apex}, choose DNS, then add or update the records listed in this review for {domain}. Keep existing MX and unrelated TXT records."
        ),
        "godaddy" => format!(
            "In GoDaddy, open My Products, choose DNS for {apex}, then add or edit the listed records for {domain}. Do not change nameservers unless this review explicitly asks for it."
        ),
        "namecheap" => format!(
            "In Namecheap, open Domain List, Manage {apex}, Advanced DNS, then merge the listed host records with the existing set. Namecheap host updates can replace omitted records, so preserve MX and TXT entries."
        ),
        "route53" => format!(
            "In AWS Route 53, open the hosted zone for {apex} and create or update the listed record sets. If the registered domain is also in Route 53 Domains, review nameserver changes separately."
        ),
        "digitalocean" => format!(
            "In DigitalOcean Networking, open Domains, select {apex}, then add or update the listed records for {domain}. DigitalOcean DNS record changes do not buy or renew the domain."
        ),
        "unstoppable" => format!(
            "In Unstoppable Domains, open records for {apex}. For standard web, copy the listed DNS records for {domain}. For web3/IPFS, add the corresponding IPFS/IPNS content records so Brave and decentralized resolvers can reach the Concierge site."
        ),
        "cloudflare" => format!(
            "In Cloudflare, open the DNS page for {apex} and add or update the listed records for {domain}. Keep orange-cloud proxy settings only where the hosting provider supports them."
        ),
        _ => format!(
            "Open the DNS management page at the provider currently authoritative for {apex}, then copy the listed records for {domain}. Keep existing mail, SPF/DKIM/DMARC, and verification records unless this review explicitly replaces them."
        ),
    }
}

fn target_host(request: &DomainSetupRequest, platform: &str) -> String {
    if let Some(host) = host_from_url(&request.target_url) {
        return host;
    }
    match platform {
        "cloudflare" => format!("{}.pages.dev", cloudflare_project_name(&request.site_name)),
        "netlify" => format!("{}.netlify.app", slug(&request.site_name, "site")),
        "github" => request
            .site_name
            .split('/')
            .next()
            .filter(|owner| !owner.trim().is_empty())
            .map(|owner| format!("{}.github.io", owner.trim().to_ascii_lowercase()))
            .unwrap_or_else(|| "username.github.io".to_string()),
        "vercel" => "cname.vercel-dns.com".to_string(),
        "firebase" => "firebase-hosting-custom-domain".to_string(),
        "ipfs" => request
            .ipns_name
            .clone()
            .or_else(|| request.cid.clone())
            .unwrap_or_else(|| "ipns-or-cid".to_string()),
        _ => "hosting-target".to_string(),
    }
}

fn cloudflare_project_for_plan(
    creds: &crate::deploy::CloudflareCreds,
    plan: &DomainSetupPlan,
) -> String {
    cloudflare_project_from_pages_url(&plan.target_url).unwrap_or_else(|| {
        if creds.project.trim().is_empty() {
            cloudflare_project_name(&plan.site_name)
        } else {
            cloudflare_project_name(&creds.project)
        }
    })
}

fn cloudflare_project_from_pages_url(input: &str) -> Option<String> {
    host_from_url(input)
        .and_then(|host| host.strip_suffix(".pages.dev").map(str::to_string))
        .filter(|project| !project.trim().is_empty())
        .map(|project| cloudflare_project_name(&project))
}

fn host_from_url(input: &str) -> Option<String> {
    let mut value = input.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    if let Some(rest) = value.strip_prefix("https://") {
        value = rest.to_string();
    } else if let Some(rest) = value.strip_prefix("http://") {
        value = rest.to_string();
    }
    let host = value.split('/').next().unwrap_or("").trim_end_matches('.');
    if host.is_empty() || host.contains(':') {
        None
    } else {
        Some(host.to_string())
    }
}

fn heuristic_apex(domain: &str) -> String {
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() <= 2 {
        domain.to_string()
    } else {
        labels[labels.len() - 2..].join(".")
    }
}

fn cloudflare_project_name(value: &str) -> String {
    slug(value, "concierge-site")
        .chars()
        .take(58)
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn slug(value: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in value.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        fallback.to_string()
    } else {
        out
    }
}

fn cloudflare_find_zone(token: &str, domain: &str) -> Result<Option<CloudflareZone>, String> {
    let api = cloudflare_api_base();
    let client = http_client();
    for candidate in zone_candidates(domain) {
        let value = ok_cloudflare_json(
            client
                .get(format!("{api}/zones?name={candidate}&per_page=1"))
                .bearer_auth(token),
            "cloudflare zone lookup",
        )?;
        let Some(zone) = value
            .get("result")
            .and_then(|result| result.as_array())
            .and_then(|items| items.first())
        else {
            continue;
        };
        let id = zone
            .get("id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "cloudflare zone response missing id".to_string())?
            .to_string();
        let name = zone
            .get("name")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "cloudflare zone response missing name".to_string())?
            .to_string();
        let status = zone
            .get("status")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        let name_servers = zone
            .get("name_servers")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        return Ok(Some(CloudflareZone {
            id,
            name,
            status,
            name_servers,
        }));
    }
    Ok(None)
}

fn cloudflare_list_dns_records(
    token: &str,
    zone_id: &str,
) -> Result<Vec<ExistingDnsRecord>, String> {
    let api = cloudflare_api_base();
    let client = http_client();
    let mut out = Vec::new();
    let mut page = 1;
    loop {
        let value = ok_cloudflare_json(
            client
                .get(format!(
                    "{api}/zones/{zone_id}/dns_records?per_page=100&page={page}"
                ))
                .bearer_auth(token),
            "cloudflare dns records",
        )?;
        let records = value
            .get("result")
            .and_then(|result| result.as_array())
            .ok_or_else(|| "cloudflare dns records response missing result".to_string())?;
        for record in records {
            out.push(ExistingDnsRecord {
                provider_id: record
                    .get("id")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                name: record
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string(),
                record_type: record
                    .get("type")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string(),
                content: record
                    .get("content")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string(),
                ttl: record
                    .get("ttl")
                    .and_then(|value| value.as_u64())
                    .and_then(|value| u32::try_from(value).ok()),
                proxied: record.get("proxied").and_then(|value| value.as_bool()),
            });
        }
        let total_pages = value
            .get("result_info")
            .and_then(|info| info.get("total_pages"))
            .and_then(|value| value.as_u64())
            .unwrap_or(page);
        if page >= total_pages {
            break;
        }
        page += 1;
    }
    Ok(out)
}

fn cloudflare_pages_add_domain(
    token: &str,
    account_id: &str,
    project: &str,
    host: &str,
) -> Result<(), String> {
    let api = cloudflare_api_base();
    let resp = http_client()
        .post(format!(
            "{api}/accounts/{account_id}/pages/projects/{project}/domains"
        ))
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": host }))
        .send()
        .map_err(|error| format!("cloudflare pages custom domain: {error}"))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if status.is_success() || text.to_ascii_lowercase().contains("already") {
        return Ok(());
    }
    Err(format!(
        "cloudflare pages custom domain: HTTP {} - {}",
        status.as_u16(),
        clip(&text)
    ))
}

fn cloudflare_create_dns_record(
    token: &str,
    zone_id: &str,
    change: &DnsRecordChange,
) -> Result<(), String> {
    let api = cloudflare_api_base();
    ok_cloudflare_json(
        http_client()
            .post(format!("{api}/zones/{zone_id}/dns_records"))
            .bearer_auth(token)
            .json(&dns_record_body(change)),
        "cloudflare create dns record",
    )?;
    Ok(())
}

fn cloudflare_update_dns_record(
    token: &str,
    zone_id: &str,
    record_id: &str,
    change: &DnsRecordChange,
) -> Result<(), String> {
    let api = cloudflare_api_base();
    ok_cloudflare_json(
        http_client()
            .put(format!("{api}/zones/{zone_id}/dns_records/{record_id}"))
            .bearer_auth(token)
            .json(&dns_record_body(change)),
        "cloudflare update dns record",
    )?;
    Ok(())
}

fn dns_record_body(change: &DnsRecordChange) -> serde_json::Value {
    let mut body = serde_json::json!({
        "type": change.record_type,
        "name": change.name,
        "content": change.content,
        "ttl": change.ttl.unwrap_or(1),
    });
    if let Some(proxied) = change.proxied {
        body["proxied"] = serde_json::Value::Bool(proxied);
    }
    body
}

fn zone_candidates(domain: &str) -> Vec<String> {
    let labels: Vec<&str> = domain.split('.').collect();
    (0..labels.len().saturating_sub(1))
        .map(|index| labels[index..].join("."))
        .collect()
}

fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent("concierge-plugin")
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_default()
}

#[cfg(test)]
fn cloudflare_api_base() -> String {
    std::env::var("CONCIERGE_DOMAIN_CLOUDFLARE_BASE")
        .unwrap_or_else(|_| "https://api.cloudflare.com/client/v4".to_string())
}

#[cfg(not(test))]
fn cloudflare_api_base() -> String {
    "https://api.cloudflare.com/client/v4".to_string()
}

fn ok_cloudflare_json(
    rb: reqwest::blocking::RequestBuilder,
    what: &str,
) -> Result<serde_json::Value, String> {
    let resp = rb.send().map_err(|error| format!("{what}: {error}"))?;
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "{what}: HTTP {} - {}",
            status.as_u16(),
            clip(&text)
        ));
    }
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("{what}: invalid JSON: {error}"))?;
    if value.get("success").and_then(|success| success.as_bool()) == Some(false) {
        return Err(format!("{what}: {}", clip(&text)));
    }
    Ok(value)
}

fn clip(value: &str) -> String {
    const MAX: usize = 500;
    let value = value.trim();
    if value.len() > MAX {
        format!("{}...", &value[..MAX])
    } else {
        value.to_string()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

    fn spawn_mock<F>(n: usize, handler: F) -> (String, Seen, std::thread::JoinHandle<()>)
    where
        F: Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..n {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, path, body) = read_request(&mut stream);
                seen2
                    .lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), body.clone()));
                let (status, json) = handler(&method, &path, &body);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (base, seen, handle)
    }

    fn read_request(stream: &mut std::net::TcpStream) -> (String, String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                let content_len = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let mut body = buf[pos + 4..].to_vec();
                while body.len() < content_len {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                let first = head.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                return (
                    parts.next().unwrap_or("").to_string(),
                    parts.next().unwrap_or("").to_string(),
                    String::from_utf8_lossy(&body).to_string(),
                );
            }
        }
        (String::new(), String::new(), String::new())
    }

    fn cf_state() -> CloudflareDomainState {
        CloudflareDomainState {
            zone: Some(CloudflareZone {
                id: "zone1".to_string(),
                name: "example.com".to_string(),
                status: "active".to_string(),
                name_servers: vec!["a.ns.cloudflare.com".to_string()],
            }),
            records: vec![
                ExistingDnsRecord {
                    provider_id: Some("mx1".to_string()),
                    name: "example.com".to_string(),
                    record_type: "MX".to_string(),
                    content: "mail.example.com".to_string(),
                    ttl: Some(3600),
                    proxied: None,
                },
                ExistingDnsRecord {
                    provider_id: Some("spf1".to_string()),
                    name: "example.com".to_string(),
                    record_type: "TXT".to_string(),
                    content: "v=spf1 include:example.net ~all".to_string(),
                    ttl: Some(3600),
                    proxied: None,
                },
            ],
            lookup_error: None,
        }
    }

    #[test]
    fn rejects_invalid_domains() {
        assert!(normalize_domain("example.org").is_ok());
        assert!(normalize_domain("https://example.org/path").is_ok());
        assert!(normalize_domain("localhost").is_err());
        assert!(normalize_domain("bad_underscore.example").is_err());
        assert!(normalize_domain("*.example.com").is_err());
    }

    #[test]
    fn provider_catalog_includes_instruction_only_registrars() {
        let providers = domain_provider_catalog();
        let ids = providers
            .iter()
            .map(|provider| provider.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(&ids[..4], &["manual", "unstoppable", "godaddy", "route53"]);
        assert!(providers.iter().any(|provider| provider.id == "porkbun"));
        assert!(providers.iter().any(|provider| provider.id == "godaddy"));
        assert!(providers
            .iter()
            .any(|provider| provider.id == "unstoppable"));
        let namecheap = providers
            .iter()
            .find(|provider| provider.id == "namecheap")
            .expect("namecheap provider");
        assert!(namecheap.capabilities.replaces_record_sets_on_update);
    }

    #[test]
    fn unstoppable_plan_keeps_standard_and_web3_tracks_visible() {
        let plan = build_domain_setup_plan(
            DomainSetupRequest {
                domain: "conciergesidekick.xyz".to_string(),
                platform: "ipfs".to_string(),
                domain_provider: Some("unstoppable".to_string()),
                site_name: "Concierge Sidekick".to_string(),
                target_url: String::new(),
                mode: DomainHostMode::Apex,
                ipns_name: Some("k51sidekick".to_string()),
                cid: None,
            },
            None,
        )
        .expect("plan");
        assert_eq!(plan.domain_provider, "unstoppable");
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.code == "unstoppable_dual_track"));
        assert!(plan.manual_steps.iter().any(|step| {
            step.title == "Open Unstoppable Domains DNS settings"
                && step.detail.contains("standard web")
                && step.detail.contains("web3/IPFS")
        }));
    }

    #[test]
    fn selected_domain_provider_adds_provider_specific_manual_guidance() {
        let plan = build_domain_setup_plan(
            DomainSetupRequest {
                domain: "example.com".to_string(),
                platform: "vercel".to_string(),
                domain_provider: Some("namecheap".to_string()),
                site_name: "Example Shop".to_string(),
                target_url: "https://example-shop.vercel.app".to_string(),
                mode: DomainHostMode::Apex,
                ipns_name: None,
                cid: None,
            },
            None,
        )
        .expect("plan");
        assert_eq!(plan.domain_provider, "namecheap");
        assert_eq!(plan.domain_provider_info.label, "Namecheap");
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.code == "provider_replaces_record_sets"));
        assert!(plan.manual_steps.iter().any(|step| {
            step.title == "Open Namecheap DNS settings"
                && step.detail.contains("Advanced DNS")
                && step.detail.contains("preserve MX")
        }));
    }

    #[test]
    fn cloudflare_pages_plan_preserves_mail_records() {
        let plan = build_domain_setup_plan(
            DomainSetupRequest {
                domain: "example.com".to_string(),
                platform: "cloudflare".to_string(),
                domain_provider: None,
                site_name: "Example Shop".to_string(),
                target_url: "https://example-shop.pages.dev".to_string(),
                mode: DomainHostMode::ApexAndWww,
                ipns_name: None,
                cid: None,
            },
            Some(cf_state()),
        )
        .expect("plan");
        assert_eq!(plan.dns_provider, "cloudflare");
        assert!(plan.can_apply_hosting);
        assert!(plan.can_apply_dns);
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.code == "mail_records_preserved"));
        assert!(plan.dns_changes.iter().any(|change| {
            change.name == "example.com"
                && change.record_type == "CNAME"
                && change.action == ChangeAction::Conflict
                && !change.auto_apply
        }));
        assert!(plan.dns_changes.iter().any(|change| {
            change.name == "www.example.com"
                && change.record_type == "CNAME"
                && change.action == ChangeAction::Create
                && change.auto_apply
        }));
    }

    #[test]
    fn dnslink_updates_only_existing_dnslink_txt() {
        let mut state = cf_state();
        state.records.push(ExistingDnsRecord {
            provider_id: Some("dnslink1".to_string()),
            name: "_dnslink.example.com".to_string(),
            record_type: "TXT".to_string(),
            content: "dnslink=/ipns/old".to_string(),
            ttl: Some(300),
            proxied: None,
        });
        let plan = build_domain_setup_plan(
            DomainSetupRequest {
                domain: "example.com".to_string(),
                platform: "ipfs".to_string(),
                domain_provider: None,
                site_name: "Example".to_string(),
                target_url: String::new(),
                mode: DomainHostMode::Apex,
                ipns_name: Some("k51new".to_string()),
                cid: None,
            },
            Some(state),
        )
        .expect("plan");
        let change = plan
            .dns_changes
            .iter()
            .find(|change| change.name == "_dnslink.example.com")
            .expect("dnslink change");
        assert_eq!(change.action, ChangeAction::Update);
        assert!(change.auto_apply);
        assert_eq!(change.conflicts[0].provider_id.as_deref(), Some("dnslink1"));
    }

    #[test]
    fn github_pages_plan_marks_one_primary_custom_domain_applyable() {
        let plan = build_domain_setup_plan(
            DomainSetupRequest {
                domain: "example.com".to_string(),
                platform: "github".to_string(),
                domain_provider: None,
                site_name: "owner/repo".to_string(),
                target_url: "https://owner.github.io/repo/".to_string(),
                mode: DomainHostMode::ApexAndWww,
                ipns_name: None,
                cid: None,
            },
            None,
        )
        .expect("plan");
        assert!(plan.can_apply_hosting);
        assert_eq!(
            plan.hosting_actions
                .iter()
                .filter(|action| action.auto_apply)
                .count(),
            1
        );
        assert!(plan
            .hosting_actions
            .iter()
            .any(|action| action.host == "www.example.com" && !action.auto_apply));
    }

    #[test]
    fn vercel_apply_adds_project_domain_without_dns_provider() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let (base, seen, handle) = spawn_mock(1, |method, path, body| {
            assert_eq!(method, "POST");
            assert_eq!(path, "/v10/projects/my-proj/domains?teamId=team%201");
            assert!(body.contains("\"name\":\"www.example.com\""));
            (200, r#"{"name":"www.example.com"}"#.to_string())
        });
        std::env::set_var("CONCIERGE_DOMAIN_VERCEL_BASE", &base);
        let plan = build_domain_setup_plan(
            DomainSetupRequest {
                domain: "www.example.com".to_string(),
                platform: "vercel".to_string(),
                domain_provider: None,
                site_name: "My Project".to_string(),
                target_url: "https://my-proj.vercel.app".to_string(),
                mode: DomainHostMode::Subdomain,
                ipns_name: None,
                cid: None,
            },
            None,
        )
        .expect("plan");
        assert!(plan.can_apply_hosting);
        assert!(!plan.can_apply_dns);
        let result = apply_domain_plan(
            &crate::deploy::DeployCredentials {
                vercel: Some(crate::deploy::VercelCreds {
                    token: "token".to_string(),
                    project: Some("my-proj".to_string()),
                    team_id: Some("team 1".to_string()),
                }),
                ..Default::default()
            },
            &plan,
        )
        .expect("apply");
        assert!(result
            .applied
            .iter()
            .any(|change| change.provider == "vercel" && change.host == "www.example.com"));
        handle.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        std::env::remove_var("CONCIERGE_DOMAIN_VERCEL_BASE");
    }

    #[test]
    fn cloudflare_apply_uses_pages_project_from_target_url() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let (base, seen, handle) = spawn_mock(1, |method, path, body| {
            assert_eq!(method, "POST");
            assert_eq!(
                path,
                "/accounts/acct/pages/projects/current-project/domains"
            );
            assert!(body.contains("\"name\":\"www.example.com\""));
            (200, r#"{"result":{"name":"www.example.com"}}"#.to_string())
        });
        std::env::set_var("CONCIERGE_DOMAIN_CLOUDFLARE_BASE", &base);
        let plan = build_domain_setup_plan(
            DomainSetupRequest {
                domain: "www.example.com".to_string(),
                platform: "cloudflare".to_string(),
                domain_provider: None,
                site_name: "Idle Athlete".to_string(),
                target_url: "https://current-project.pages.dev".to_string(),
                mode: DomainHostMode::Subdomain,
                ipns_name: None,
                cid: None,
            },
            None,
        )
        .expect("plan");
        assert!(plan.can_apply_hosting);
        let result = apply_domain_plan(
            &crate::deploy::DeployCredentials {
                cloudflare: Some(crate::deploy::CloudflareCreds {
                    token: "token".to_string(),
                    account_id: "acct".to_string(),
                    project: "stale-project".to_string(),
                    refresh_token: None,
                    expires_at: None,
                }),
                ..Default::default()
            },
            &plan,
        )
        .expect("apply");
        assert!(result.applied.iter().any(|change| {
            change.provider == "cloudflare_pages" && change.host == "www.example.com"
        }));
        handle.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        std::env::remove_var("CONCIERGE_DOMAIN_CLOUDFLARE_BASE");
    }
}

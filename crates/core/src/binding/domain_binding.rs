use std::fs::OpenOptions;
use std::io::Write;

use super::*;

fn domain_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

impl MemCli {
    /// Build a reviewed custom-domain setup plan. This is read-only: when a
    /// Cloudflare account is connected we inspect zones and DNS records, but no
    /// hosting or DNS mutation happens here.
    pub fn review_domain_setup(
        &self,
        request: crate::domain::DomainSetupRequest,
    ) -> Result<crate::domain::DomainSetupPlan> {
        let cf_state = match self.cloudflare_refreshed() {
            Ok(creds) if !creds.token.trim().is_empty() => {
                match crate::domain::cloudflare_domain_state(&creds.token, &request.domain) {
                    Ok(state) => Some(state),
                    Err(error) => Some(crate::domain::CloudflareDomainState {
                        zone: None,
                        records: Vec::new(),
                        lookup_error: Some(error),
                    }),
                }
            }
            _ => None,
        };
        crate::domain::build_domain_setup_plan(request, cf_state).map_err(Error::Io)
    }

    /// Apply one reviewed custom-domain plan. Hosting-provider custom-domain
    /// associations run through the connected deploy credentials where supported;
    /// Cloudflare DNS create/update actions run only when the reviewed plan marked
    /// them safe. Registrar nameserver changes remain manual until a registrar
    /// adapter exists.
    pub fn apply_domain_setup(
        &self,
        reviewed: &crate::domain::DomainSetupPlan,
        password: &str,
    ) -> Result<crate::domain::DomainApplyResult> {
        let _policy_lock = self.policy_lock()?;
        self.verify_password_unlocked(password)?;
        let mut creds = self.deploy_credentials()?;
        if creds.cloudflare.is_some()
            && (reviewed.can_apply_dns || reviewed.platform == "cloudflare")
        {
            creds.cloudflare = Some(self.cloudflare_refreshed()?);
        }
        if creds.firebase.is_some() && reviewed.platform == "firebase" {
            creds.firebase = Some(self.firebase_refreshed()?);
        }
        let result = crate::domain::apply_domain_plan(&creds, reviewed).map_err(Error::Io)?;
        self.append_domain_receipt(reviewed, &result)?;
        Ok(result)
    }

    fn domain_receipts_path(&self) -> Result<std::path::PathBuf> {
        Ok(self.security_dir()?.join("domain-receipts.jsonl"))
    }

    fn append_domain_receipt(
        &self,
        reviewed: &crate::domain::DomainSetupPlan,
        result: &crate::domain::DomainApplyResult,
    ) -> Result<()> {
        self.ensure_security_dir()?;
        let identity = self.identity()?;
        let receipt = serde_json::json!({
            "type": "domain_setup_receipt",
            "version": 1,
            "unix_time": domain_now_secs(),
            "agent_id": identity.agent_id().0,
            "domain": reviewed.domain,
            "platform": reviewed.platform,
            "plan_digest": reviewed.plan_digest,
            "applied": result.applied,
            "skipped": result.skipped,
        });
        let path = self.domain_receipts_path()?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| Error::Io(format!("open domain receipts: {error}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = file.metadata() {
                let mut permissions = metadata.permissions();
                permissions.set_mode(0o600);
                let _ = file.set_permissions(permissions);
            }
        }
        let line = serde_json::to_string(&receipt)
            .map_err(|error| Error::Io(format!("serialize domain receipt: {error}")))?;
        writeln!(file, "{line}")
            .map_err(|error| Error::Io(format!("write domain receipt: {error}")))
    }
}

use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;

/// Count-only summary of redactions performed. Never stores raw redacted values.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RedactionSummary {
    pub paths: usize,
    pub users: usize,
    pub hosts: usize,
    pub ips: usize,
    pub emails: usize,
    pub sids: usize,
    pub macs: usize,
    pub serials: usize,
    pub secrets: usize,
}

impl RedactionSummary {
    pub fn total(&self) -> usize {
        self.paths
            + self.users
            + self.hosts
            + self.ips
            + self.emails
            + self.sids
            + self.macs
            + self.serials
            + self.secrets
    }

    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        let push = |out: &mut Vec<String>, n: usize, singular: &str, plural: &str| {
            if n == 1 {
                out.push(format!("1 {}", singular));
            } else if n > 1 {
                out.push(format!("{} {}", n, plural));
            }
        };

        push(&mut parts, self.paths, "path", "paths");
        push(&mut parts, self.users, "user", "users");
        push(&mut parts, self.hosts, "host", "hosts");
        push(&mut parts, self.ips, "IP", "IPs");
        push(&mut parts, self.emails, "email", "emails");
        push(&mut parts, self.sids, "SID", "SIDs");
        push(&mut parts, self.macs, "MAC", "MACs");
        push(&mut parts, self.serials, "serial", "serials");
        push(&mut parts, self.secrets, "secret", "secrets");

        if self.total() == 0 {
            "No PII or secrets detected".to_string()
        } else {
            format!("Redacted {}", parts.join(", "))
        }
    }
}

/// Deterministic, session-scoped privacy sanitizer.
///
/// Maps matched PII values to consistent numbered placeholders (`<USER_1>`, `<IP_1>`, etc.)
/// for the lifetime of the session, while replacing secrets with `[REDACTED_SECRET]`.
pub struct Redactor {
    user_map: HashMap<String, String>,
    host_map: HashMap<String, String>,
    ip_map: HashMap<String, String>,
    email_map: HashMap<String, String>,
    sid_map: HashMap<String, String>,
    mac_map: HashMap<String, String>,
    serial_map: HashMap<String, String>,

    re_bearer: Regex,
    re_api_key: Regex,
    re_kv_secret: Regex,
    re_email: Regex,
    re_sid: Regex,
    re_win_user_path: Regex,
    re_unix_user_path: Regex,
    re_mac: Regex,
    re_ipv4: Regex,
    re_serial: Regex,
    re_host_prefix: Regex,
    re_host_kv: Regex,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self {
            user_map: HashMap::new(),
            host_map: HashMap::new(),
            ip_map: HashMap::new(),
            email_map: HashMap::new(),
            sid_map: HashMap::new(),
            mac_map: HashMap::new(),
            serial_map: HashMap::new(),

            // Secret patterns
            re_bearer: Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._\-]{8,}").unwrap(),
            re_api_key: Regex::new(r"\b(?:sk-[A-Za-z0-9_\-]{10,}|AIza[0-9A-Za-z_\-]{16,}|ghp_[A-Za-z0-9]{20,})\b").unwrap(),
            re_kv_secret: Regex::new(
                r#"(?i)\b([A-Za-z0-9_]*(?:API_?KEY|CLIENT_?SECRET|ACCESS_?KEY|PRIVATE_?KEY|SECRET|PASSWORD|PASSWD|TOKEN|_KEY|_TOKEN)[A-Za-z0-9_]*)(\s*[:=]\s*)(?:"([^"]+)"|'([^']+)'|([^\s,;]+))"#,
            )
            .unwrap(),

            // Email
            re_email: Regex::new(r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b").unwrap(),

            // Windows SID
            re_sid: Regex::new(r"\bS-1-\d+(?:-\d+)+\b").unwrap(),

            // User-identifying paths
            re_win_user_path: Regex::new(r"(?i)([A-Z]:\\Users\\)([^\\/:*?<>|\r\n]+)").unwrap(),
            re_unix_user_path: Regex::new(r#"(/(?:Users|home)/)([^/\s"'<>]+)"#).unwrap(),

            // MAC address
            re_mac: Regex::new(r"\b(?:[0-9A-Fa-f]{2}[:\-]){5}[0-9A-Fa-f]{2}\b").unwrap(),

            // Candidate IPv4 address (validated for 0..=255 and surrounding boundaries)
            re_ipv4: Regex::new(r"\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}").unwrap(),

            // Serial number (contextual to avoid touching hardware IDs / event IDs)
            re_serial: Regex::new(
                r#"(?i)\b(serial(?:[_\s\-]?(?:number|no))?|s/n)\s*([:=])\s*([A-Za-z0-9\-]{6,})"#,
            )
            .unwrap(),

            // Common Windows auto-generated hostnames
            re_host_prefix: Regex::new(r"\b(?:DESKTOP|LAPTOP|WIN)-[A-Z0-9]{4,}\b").unwrap(),

            // Contextual hostname
            re_host_kv: Regex::new(
                r#"(?i)\b(host(?:name)?|computer[_\s\-]?name|machine[_\s\-]?name)\s*([:=])\s*([A-Za-z0-9][A-Za-z0-9.\-]{2,})"#,
            )
            .unwrap(),
        }
    }

    pub fn redact_str(&mut self, input: &str) -> (String, RedactionSummary) {
        let mut summary = RedactionSummary::default();
        let mut text = input.to_string();

        // 1. Secrets first so bearer/API keys aren't partially mangled by other rules.
        text = self.redact_secrets(&text, &mut summary);

        // 2. Emails
        text = self.redact_emails(&text, &mut summary);

        // 3. Windows SIDs
        text = self.redact_sids(&text, &mut summary);

        // 4. User-identifying paths (Windows & Unix)
        text = self.redact_user_paths(&text, &mut summary);

        // 5. MAC addresses
        text = self.redact_macs(&text, &mut summary);

        // 6. IPv4 addresses (preserving driver versions like 32.0.15.6614)
        text = self.redact_ipv4(&text, &mut summary);

        // 7. Serial numbers
        text = self.redact_serials(&text, &mut summary);

        // 8. Hostnames
        text = self.redact_hosts(&text, &mut summary);

        (text, summary)
    }

    pub fn redact_json(&mut self, value: &Value) -> (Value, RedactionSummary) {
        let mut summary = RedactionSummary::default();
        let out = self.redact_json_inner(value, None, &mut summary);
        (out, summary)
    }

    fn redact_json_inner(
        &mut self,
        value: &Value,
        key: Option<&str>,
        summary: &mut RedactionSummary,
    ) -> Value {
        match value {
            Value::String(s) => {
                if let Some(k) = key {
                    let lk = k.to_ascii_lowercase();
                    if is_already_placeholder(s) {
                        return Value::String(s.clone());
                    }
                    if matches!(
                        lk.as_str(),
                        "password"
                            | "passwd"
                            | "secret"
                            | "api_key"
                            | "apikey"
                            | "access_token"
                            | "auth_token"
                            | "token"
                    ) {
                        summary.secrets += 1;
                        return Value::String("[REDACTED_SECRET]".to_string());
                    }
                    if matches!(lk.as_str(), "username" | "user" | "user_name") {
                        summary.users += 1;
                        return Value::String(assign_placeholder(
                            &mut self.user_map,
                            "USER",
                            s,
                        ));
                    }
                    if matches!(
                        lk.as_str(),
                        "hostname" | "host" | "computer_name" | "machine_name"
                    ) {
                        summary.hosts += 1;
                        return Value::String(assign_placeholder(
                            &mut self.host_map,
                            "HOST",
                            s,
                        ));
                    }
                    if matches!(lk.as_str(), "serial" | "serial_number" | "device_serial") {
                        summary.serials += 1;
                        return Value::String(assign_placeholder(
                            &mut self.serial_map,
                            "SERIAL",
                            s,
                        ));
                    }
                }
                let (sanitized, s_sum) = self.redact_str(s);
                merge_summary(summary, &s_sum);
                Value::String(sanitized)
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| self.redact_json_inner(item, key, summary))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(k.clone(), self.redact_json_inner(v, Some(k), summary));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    fn redact_secrets(&self, input: &str, summary: &mut RedactionSummary) -> String {
        let out = self.re_bearer.replace_all(input, |_caps: &regex::Captures| {
            summary.secrets += 1;
            "Bearer [REDACTED_SECRET]"
        });
        let out = self.re_api_key.replace_all(&out, |_caps: &regex::Captures| {
            summary.secrets += 1;
            "[REDACTED_SECRET]"
        });
        let mut kv_out = String::with_capacity(out.len());
        let mut last = 0;
        for caps in self.re_kv_secret.captures_iter(&out) {
            let full = caps.get(0).unwrap();
            let key = &caps[1];
            let sep = &caps[2];
            let raw_val = caps
                .get(3)
                .or_else(|| caps.get(4))
                .or_else(|| caps.get(5))
                .map(|m| m.as_str())
                .unwrap_or("");
            let key_upper = key.to_ascii_uppercase();
            let preceded_by_backslash = out[..full.start()].ends_with('\\');
            let is_hardware_id_token = preceded_by_backslash
                || key_upper.starts_with("DEV_")
                || key_upper.starts_with("VEN_");

            kv_out.push_str(&out[last..full.start()]);
            if is_hardware_id_token || raw_val == "[REDACTED_SECRET]" {
                kv_out.push_str(full.as_str());
            } else {
                summary.secrets += 1;
                kv_out.push_str(key);
                kv_out.push_str(sep);
                if caps.get(3).is_some() {
                    kv_out.push_str("\"[REDACTED_SECRET]\"");
                } else if caps.get(4).is_some() {
                    kv_out.push_str("'[REDACTED_SECRET]'");
                } else {
                    kv_out.push_str("[REDACTED_SECRET]");
                }
            }
            last = full.end();
        }
        kv_out.push_str(&out[last..]);
        kv_out
    }

    fn redact_emails(&mut self, input: &str, summary: &mut RedactionSummary) -> String {
        let mut out = String::with_capacity(input.len());
        let mut last = 0;
        for m in self.re_email.find_iter(input) {
            out.push_str(&input[last..m.start()]);
            let ph = assign_placeholder(&mut self.email_map, "EMAIL", m.as_str());
            summary.emails += 1;
            out.push_str(&ph);
            last = m.end();
        }
        out.push_str(&input[last..]);
        out
    }

    fn redact_sids(&mut self, input: &str, summary: &mut RedactionSummary) -> String {
        let mut out = String::with_capacity(input.len());
        let mut last = 0;
        for m in self.re_sid.find_iter(input) {
            out.push_str(&input[last..m.start()]);
            let ph = assign_placeholder(&mut self.sid_map, "SID", m.as_str());
            summary.sids += 1;
            out.push_str(&ph);
            last = m.end();
        }
        out.push_str(&input[last..]);
        out
    }

    fn redact_user_paths(&mut self, input: &str, summary: &mut RedactionSummary) -> String {
        let mut stage1 = String::with_capacity(input.len());
        let mut last = 0;
        for caps in self.re_win_user_path.captures_iter(input) {
            let full = caps.get(0).unwrap();
            let prefix = caps.get(1).unwrap().as_str();
            let user = caps.get(2).unwrap().as_str();
            stage1.push_str(&input[last..full.start()]);
            if is_already_placeholder(user) || is_builtin_windows_user(user) {
                stage1.push_str(full.as_str());
            } else {
                let ph = assign_placeholder(&mut self.user_map, "USER", user);
                summary.paths += 1;
                stage1.push_str(prefix);
                stage1.push_str(&ph);
            }
            last = full.end();
        }
        stage1.push_str(&input[last..]);

        let mut stage2 = String::with_capacity(stage1.len());
        let mut last = 0;
        for caps in self.re_unix_user_path.captures_iter(&stage1) {
            let full = caps.get(0).unwrap();
            let prefix = caps.get(1).unwrap().as_str();
            let user = caps.get(2).unwrap().as_str();
            stage2.push_str(&stage1[last..full.start()]);
            if is_already_placeholder(user) || user.eq_ignore_ascii_case("shared") {
                stage2.push_str(full.as_str());
            } else {
                let ph = assign_placeholder(&mut self.user_map, "USER", user);
                summary.paths += 1;
                stage2.push_str(prefix);
                stage2.push_str(&ph);
            }
            last = full.end();
        }
        stage2.push_str(&stage1[last..]);
        stage2
    }

    fn redact_macs(&mut self, input: &str, summary: &mut RedactionSummary) -> String {
        let mut out = String::with_capacity(input.len());
        let mut last = 0;
        for m in self.re_mac.find_iter(input) {
            out.push_str(&input[last..m.start()]);
            let normalized = m.as_str().to_ascii_uppercase().replace('-', ":");
            let ph = assign_placeholder(&mut self.mac_map, "MAC", &normalized);
            summary.macs += 1;
            out.push_str(&ph);
            last = m.end();
        }
        out.push_str(&input[last..]);
        out
    }

    fn redact_ipv4(&mut self, input: &str, summary: &mut RedactionSummary) -> String {
        let mut out = String::with_capacity(input.len());
        let mut last = 0;
        for m in self.re_ipv4.find_iter(input) {
            let candidate = m.as_str();
            let prev = input[..m.start()].chars().next_back();
            let next = input[m.end()..].chars().next();

            // Skip if embedded inside a longer dotted version/identifier (e.g. 1.2.3.4.5 or 32.0.15.6614).
            let bounded_before = match prev {
                None => true,
                Some(c) => !c.is_ascii_alphanumeric() && c != '.',
            };
            let bounded_after = match next {
                None => true,
                Some(c) => !c.is_ascii_alphanumeric() && c != '.',
            };

            let valid_octets = candidate
                .split('.')
                .all(|oct| oct.parse::<u8>().is_ok());

            out.push_str(&input[last..m.start()]);
            if bounded_before && bounded_after && valid_octets {
                let ph = assign_placeholder(&mut self.ip_map, "IP", candidate);
                summary.ips += 1;
                out.push_str(&ph);
            } else {
                out.push_str(candidate);
            }
            last = m.end();
        }
        out.push_str(&input[last..]);
        out
    }

    fn redact_serials(&mut self, input: &str, summary: &mut RedactionSummary) -> String {
        let mut out = String::with_capacity(input.len());
        let mut last = 0;
        for caps in self.re_serial.captures_iter(input) {
            let full = caps.get(0).unwrap();
            let label = caps.get(1).unwrap().as_str();
            let sep = caps.get(2).unwrap().as_str();
            let raw = caps.get(3).unwrap().as_str();
            out.push_str(&input[last..full.start()]);
            if is_already_placeholder(raw) {
                out.push_str(full.as_str());
            } else {
                let ph = assign_placeholder(&mut self.serial_map, "SERIAL", raw);
                summary.serials += 1;
                out.push_str(label);
                out.push_str(sep);
                out.push(' ');
                out.push_str(&ph);
            }
            last = full.end();
        }
        out.push_str(&input[last..]);
        out
    }

    fn redact_hosts(&mut self, input: &str, summary: &mut RedactionSummary) -> String {
        let mut stage1 = String::with_capacity(input.len());
        let mut last = 0;
        for m in self.re_host_prefix.find_iter(input) {
            stage1.push_str(&input[last..m.start()]);
            let ph = assign_placeholder(&mut self.host_map, "HOST", m.as_str());
            summary.hosts += 1;
            stage1.push_str(&ph);
            last = m.end();
        }
        stage1.push_str(&input[last..]);

        let mut stage2 = String::with_capacity(stage1.len());
        let mut last = 0;
        for caps in self.re_host_kv.captures_iter(&stage1) {
            let full = caps.get(0).unwrap();
            let label = caps.get(1).unwrap().as_str();
            let sep = caps.get(2).unwrap().as_str();
            let raw = caps.get(3).unwrap().as_str();
            stage2.push_str(&stage1[last..full.start()]);
            if is_already_placeholder(raw) {
                stage2.push_str(full.as_str());
            } else {
                let ph = assign_placeholder(&mut self.host_map, "HOST", raw);
                summary.hosts += 1;
                stage2.push_str(label);
                stage2.push_str(sep);
                stage2.push(' ');
                stage2.push_str(&ph);
            }
            last = full.end();
        }
        stage2.push_str(&stage1[last..]);
        stage2
    }
}

fn assign_placeholder(map: &mut HashMap<String, String>, prefix: &str, raw: &str) -> String {
    let key = raw.to_ascii_lowercase();
    if let Some(existing) = map.get(&key) {
        return existing.clone();
    }
    let idx = map.len() + 1;
    let placeholder = format!("<{}_{}>", prefix, idx);
    map.insert(key, placeholder.clone());
    placeholder
}

fn is_already_placeholder(s: &str) -> bool {
    if s == "[REDACTED_SECRET]" {
        return true;
    }
    let Some(inner) = s.strip_prefix('<').and_then(|v| v.strip_suffix('>')) else {
        return false;
    };
    let Some((prefix, num)) = inner.rsplit_once('_') else {
        return false;
    };
    !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
        && matches!(
            prefix,
            "USER" | "HOST" | "IP" | "EMAIL" | "SID" | "MAC" | "SERIAL"
        )
}

fn is_builtin_windows_user(user: &str) -> bool {
    matches!(
        user.to_ascii_lowercase().as_str(),
        "public" | "default" | "default user" | "all users"
    )
}

fn merge_summary(dst: &mut RedactionSummary, src: &RedactionSummary) {
    dst.paths += src.paths;
    dst.users += src.users;
    dst.hosts += src.hosts;
    dst.ips += src.ips;
    dst.emails += src.emails;
    dst.sids += src.sids;
    dst.macs += src.macs;
    dst.serials += src.serials;
    dst.secrets += src.secrets;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_pii_and_keeps_consistent_session_placeholders() {
        let mut r = Redactor::new();
        let input = "Config at C:\\Users\\arjun\\AppData\\state.json and log C:\\Users\\arjun\\logs\\app.log on LAPTOP-ASUS4060 ip 192.168.1.42 email arjun@example.com SID S-1-5-21-111-222-333-1001 mac A4:B1:C2:D3:E4:F5 S/N: R8NRCX012345678 Bearer sk-abcdef1234567890";
        let (out, sum) = r.redact_str(input);

        assert!(!out.contains("arjun"));
        assert!(!out.contains("LAPTOP-ASUS4060"));
        assert!(!out.contains("192.168.1.42"));
        assert!(!out.contains("arjun@example.com"));
        assert!(!out.contains("S-1-5-21-111-222-333-1001"));
        assert!(!out.contains("A4:B1:C2:D3:E4:F5"));
        assert!(!out.contains("R8NRCX012345678"));
        assert!(!out.contains("sk-abcdef1234567890"));

        assert_eq!(out.matches("<USER_1>").count(), 2);
        assert!(out.contains("<HOST_1>"));
        assert!(out.contains("<IP_1>"));
        assert!(out.contains("<EMAIL_1>"));
        assert!(out.contains("<SID_1>"));
        assert!(out.contains("<MAC_1>"));
        assert!(out.contains("<SERIAL_1>"));
        assert!(out.contains("[REDACTED_SECRET]"));
        assert_eq!(sum.paths, 2);
        assert_eq!(sum.ips, 1);
        assert_eq!(sum.secrets, 1);
    }

    #[test]
    fn preserves_hardware_ids_drivers_refresh_rates_and_event_ids() {
        let mut r = Redactor::new();
        let input = json!({
            "gpu_pnp_id": "PCI\\VEN_10DE&DEV_28E0&SUBSYS_14631043",
            "gpu_name": "NVIDIA GeForce RTX 4060 Laptop GPU",
            "refresh_rate": "165Hz",
            "driver_version": "32.0.15.6614",
            "event_id": 10016,
            "config_path": "C:\\Users\\arjun\\AppData\\Local\\cfg.json",
            "ip": "192.168.1.42"
        });
        let (out, sum) = r.redact_json(&input);
        assert_eq!(
            out["gpu_pnp_id"],
            "PCI\\VEN_10DE&DEV_28E0&SUBSYS_14631043"
        );
        assert_eq!(out["gpu_name"], "NVIDIA GeForce RTX 4060 Laptop GPU");
        assert_eq!(out["refresh_rate"], "165Hz");
        assert_eq!(out["driver_version"], "32.0.15.6614");
        assert_eq!(out["event_id"], 10016);
        assert_eq!(out["ip"], "<IP_1>");
        assert_eq!(
            out["config_path"],
            "C:\\Users\\<USER_1>\\AppData\\Local\\cfg.json"
        );
        assert_eq!(sum.paths, 1);
        assert_eq!(sum.ips, 1);
    }

    #[test]
    fn summary_never_contains_raw_values() {
        let mut r = Redactor::new();
        let (_, sum) = r.redact_str("C:\\Users\\secretname\\a C:\\Users\\secretname\\b 10.0.0.1");
        let text = sum.format_summary();
        assert_eq!(text, "Redacted 2 paths, 1 IP");
        assert!(!text.contains("secretname"));
        assert!(!text.contains("10.0.0.1"));
    }

    #[test]
    fn redacts_generic_env_secret_assignments() {
        let mut r = Redactor::new();
        let input = "GROQ_KEY=abc123xyz\nDB_PASSWORD: \"my_super_secret\"\ncustom_token='tok_999'\nAWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI";
        let (out, sum) = r.redact_str(input);

        assert!(!out.contains("abc123xyz"));
        assert!(!out.contains("my_super_secret"));
        assert!(!out.contains("tok_999"));
        assert!(!out.contains("wJalrXUtnFEMI"));

        assert!(out.contains("GROQ_KEY=[REDACTED_SECRET]"));
        assert!(out.contains("DB_PASSWORD: \"[REDACTED_SECRET]\""));
        assert!(out.contains("custom_token='[REDACTED_SECRET]'"));
        assert!(out.contains("AWS_SECRET_ACCESS_KEY=[REDACTED_SECRET]"));
        assert_eq!(sum.secrets, 4);
    }

    #[test]
    fn hardware_ids_remain_intact_and_do_not_increment_secret_count() {
        let mut r = Redactor::new();
        let input = "PCI\\VEN_10DE&DEV_28A0&SUBSYS_1234&REV_A1 USB\\VID_046D&PID_C52B ACPI\\PNP0C0A HID\\VID_046D&PID_C52B&MI_00 DEV_FAKE_KEY=123 VEN_FAKE_TOKEN=456 ACPI\\SOME_KEY=789";
        let (out, sum) = r.redact_str(input);

        assert_eq!(out, input);
        assert_eq!(sum.secrets, 0);
    }

    #[test]
    fn already_redacted_secrets_are_not_double_redacted() {
        let mut r = Redactor::new();
        let input = "GROQ_KEY=[REDACTED_SECRET] DB_PASSWORD: \"[REDACTED_SECRET]\" custom_token='[REDACTED_SECRET]' Bearer [REDACTED_SECRET]";
        let (out, sum) = r.redact_str(input);

        assert_eq!(out, input);
        assert_eq!(sum.secrets, 0);
    }
}

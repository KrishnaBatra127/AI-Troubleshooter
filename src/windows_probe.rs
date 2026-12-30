use serde_json::{json, Value};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Strict read-only allowlist of known OEM power utility services.
pub const VENDOR_SERVICE_ALLOWLIST: &[&str] = &[
    "ArmouryCrateControlInterface",
    "ASUSOptimization",
    "ArmouryCrateService",
    "LenovoVantageService",
    "ImControllerService",
    "OmenCap",
    "AWCCService",
];

#[cfg(windows)]
const PROBE_SCRIPT: &str = r#"
$bat = @(Get-CimInstance -ClassName Win32_Battery -ErrorAction SilentlyContinue | Where-Object { $null -ne $_ } | Select-Object BatteryStatus)
$gpus = @(Get-CimInstance -ClassName Win32_VideoController -ErrorAction SilentlyContinue | Where-Object { $null -ne $_ } | ForEach-Object {
    [PSCustomObject]@{
        name = $_.Name
        driver_version = $_.DriverVersion
        pnp_device_id = $_.PNPDeviceID
        current_refresh_rate_hz = $_.CurrentRefreshRate
    }
})
$allow = @('ArmouryCrateControlInterface','ASUSOptimization','ArmouryCrateService','LenovoVantageService','ImControllerService','OmenCap','AWCCService')
$svcs = @(Get-Service -Name $allow -ErrorAction SilentlyContinue | Where-Object { $null -ne $_ } | ForEach-Object {
    [PSCustomObject]@{
        name = $_.Name
        status = $_.Status.ToString()
    }
})
$evts = try {
    @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Microsoft-Windows-Kernel-Power'; Id = 105 } -MaxEvents 5 -ErrorAction SilentlyContinue | Where-Object { $null -ne $_ } | ForEach-Object {
        [PSCustomObject]@{
            event_id = $_.Id
            source = $_.ProviderName
            time_created = if ($_.TimeCreated) { $_.TimeCreated.ToUniversalTime().ToString('o') } else { $null }
            message = $_.Message
        }
    })
} catch {
    @()
}
[PSCustomObject]@{
    battery = $bat
    gpus = $gpus
    vendor_services = $svcs
    recent_power_events = $evts
} | ConvertTo-Json -Compress -Depth 4
"#;

/// Gather real, safe, non-Admin read-only Windows power diagnostics.
///
/// Returns a compact JSON object containing `power_source`, `current_refresh_rate_hz`,
/// `gpus`, `vendor_services`, and `recent_power_events`.
#[cfg(windows)]
pub fn run_get_power_environment() -> Result<Value, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", PROBE_SCRIPT])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to launch powershell.exe for live probe: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("exit status {}", output.status)
        } else {
            format!("exit status {}: {}", output.status, stderr)
        };
        return Err(format!("PowerShell live probe failed ({})", detail));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_probe_output(&stdout)
}

#[cfg(not(windows))]
pub fn run_get_power_environment() -> Result<Value, String> {
    Err("live Windows probe is only supported on Windows targets".to_string())
}

/// Parse and normalize raw PowerShell `ConvertTo-Json` output into the compact schema
/// expected by the harness and LLM. Handles PowerShell's single-object vs. array quirks,
/// missing battery entries, and empty event lists.
pub fn parse_probe_output(raw: &str) -> Result<Value, String> {
    let cleaned = raw.trim().trim_start_matches('\u{feff}');
    if cleaned.is_empty() {
        return Err("PowerShell live probe returned empty output".to_string());
    }

    let root: Value = serde_json::from_str(cleaned)
        .map_err(|e| format!("failed to parse PowerShell probe JSON: {}", e))?;

    if !root.is_object() {
        return Err("PowerShell live probe JSON root must be an object".to_string());
    }

    let power_source = resolve_power_source(root.get("battery"));

    let gpus: Vec<Value> = as_array_items(root.get("gpus"))
        .into_iter()
        .filter_map(normalize_gpu)
        .collect();

    let current_refresh_rate_hz = gpus
        .iter()
        .find_map(|g| g.get("current_refresh_rate_hz").and_then(Value::as_u64))
        .filter(|&hz| hz > 0);

    let vendor_services: Vec<Value> = as_array_items(root.get("vendor_services"))
        .into_iter()
        .filter_map(normalize_service)
        .collect();

    let recent_power_events: Vec<Value> = as_array_items(root.get("recent_power_events"))
        .into_iter()
        .take(5)
        .filter_map(normalize_event)
        .collect();

    Ok(json!({
        "power_source": power_source,
        "current_refresh_rate_hz": current_refresh_rate_hz,
        "gpus": gpus,
        "vendor_services": vendor_services,
        "recent_power_events": recent_power_events
    }))
}

fn resolve_power_source(battery: Option<&Value>) -> &'static str {
    let items = as_array_items(battery);
    let Some(first) = items.first() else {
        // Desktops or systems without a reported battery default to AC.
        return "AC";
    };

    let status = first
        .get("BatteryStatus")
        .or_else(|| first.get("battery_status"))
        .and_then(Value::as_u64);

    match status {
        Some(1) => "Battery",
        Some(2) => "AC",
        Some(_) => "Unknown",
        None => "Unknown",
    }
}

fn normalize_gpu(item: &Value) -> Option<Value> {
    let obj = item.as_object()?;
    let name = obj
        .get("name")
        .or_else(|| obj.get("Name"))
        .cloned()
        .unwrap_or(Value::Null);
    let driver_version = obj
        .get("driver_version")
        .or_else(|| obj.get("DriverVersion"))
        .cloned()
        .unwrap_or(Value::Null);
    let pnp_device_id = obj
        .get("pnp_device_id")
        .or_else(|| obj.get("PNPDeviceID"))
        .cloned()
        .unwrap_or(Value::Null);
    let current_refresh_rate_hz = obj
        .get("current_refresh_rate_hz")
        .or_else(|| obj.get("CurrentRefreshRate"))
        .and_then(Value::as_u64)
        .filter(|&hz| hz > 0)
        .map(Value::from)
        .unwrap_or(Value::Null);

    if name.is_null()
        && driver_version.is_null()
        && pnp_device_id.is_null()
        && current_refresh_rate_hz.is_null()
    {
        return None;
    }

    Some(json!({
        "name": name,
        "driver_version": driver_version,
        "pnp_device_id": pnp_device_id,
        "current_refresh_rate_hz": current_refresh_rate_hz
    }))
}

fn normalize_service(item: &Value) -> Option<Value> {
    let obj = item.as_object()?;
    let name = obj
        .get("name")
        .or_else(|| obj.get("Name"))
        .and_then(Value::as_str)?
        .trim();
    if !VENDOR_SERVICE_ALLOWLIST
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let status = obj
        .get("status")
        .or_else(|| obj.get("Status"))
        .and_then(Value::as_str)
        .unwrap_or("Unknown");

    Some(json!({
        "name": name,
        "status": status
    }))
}

fn normalize_event(item: &Value) -> Option<Value> {
    let obj = item.as_object()?;
    let event_id = obj
        .get("event_id")
        .or_else(|| obj.get("Id"))
        .filter(|v| !v.is_null())?
        .clone();
    let source = obj
        .get("source")
        .or_else(|| obj.get("ProviderName"))
        .cloned()
        .unwrap_or_else(|| json!("Microsoft-Windows-Kernel-Power"));
    let time_created = obj
        .get("time_created")
        .or_else(|| obj.get("TimeCreated"))
        .cloned()
        .unwrap_or(Value::Null);
    let message = obj
        .get("message")
        .or_else(|| obj.get("Message"))
        .cloned()
        .unwrap_or(Value::Null);

    Some(json!({
        "event_id": event_id,
        "source": source,
        "time_created": time_created,
        "message": message
    }))
}

/// Normalize PowerShell's `ConvertTo-Json` quirk where 0 items => null/missing,
/// 1 item => object, and N items => array.
fn as_array_items(value: Option<&Value>) -> Vec<&Value> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(single) => vec![single],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_gpu_missing_battery_and_empty_events() {
        let sample = r#"
        {
            "battery": null,
            "gpus": {
                "name": "NVIDIA GeForce RTX 4060 Laptop GPU",
                "driver_version": "32.0.15.6614",
                "pnp_device_id": "PCI\\VEN_10DE&DEV_28E0&SUBSYS_14631043",
                "current_refresh_rate_hz": 165
            },
            "vendor_services": {
                "name": "ArmouryCrateControlInterface",
                "status": "Running"
            },
            "recent_power_events": null
        }
        "#;

        let parsed = parse_probe_output(sample).expect("sample should parse");
        assert_eq!(parsed["power_source"], "AC");
        assert_eq!(parsed["current_refresh_rate_hz"], 165);
        assert_eq!(parsed["gpus"].as_array().unwrap().len(), 1);
        assert_eq!(
            parsed["gpus"][0]["pnp_device_id"],
            "PCI\\VEN_10DE&DEV_28E0&SUBSYS_14631043"
        );
        assert_eq!(parsed["vendor_services"].as_array().unwrap().len(), 1);
        assert_eq!(
            parsed["vendor_services"][0]["name"],
            "ArmouryCrateControlInterface"
        );
        assert_eq!(parsed["vendor_services"][0]["status"], "Running");
        assert_eq!(parsed["recent_power_events"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn parses_battery_mode_multiple_gpus_allowlist_and_event_cap() {
        let sample = r#"
        {
            "battery": [{ "BatteryStatus": 1 }],
            "gpus": [
                {
                    "name": "AMD Radeon 780M Graphics",
                    "driver_version": "31.0.22011.4008",
                    "pnp_device_id": "PCI\\VEN_1002&DEV_15BF",
                    "current_refresh_rate_hz": 60
                },
                {
                    "name": "NVIDIA GeForce RTX 4060 Laptop GPU",
                    "driver_version": "32.0.15.6614",
                    "pnp_device_id": "PCI\\VEN_10DE&DEV_28E0",
                    "current_refresh_rate_hz": 0
                }
            ],
            "vendor_services": [
                { "name": "LenovoVantageService", "status": "Running" },
                { "name": "UnlistedService", "status": "Running" }
            ],
            "recent_power_events": [
                { "event_id": 105, "source": "Microsoft-Windows-Kernel-Power", "time_created": "2026-12-27T10:00:00Z", "message": "Power source change 1" },
                { "event_id": 105, "source": "Microsoft-Windows-Kernel-Power", "time_created": "2026-12-27T09:00:00Z", "message": "Power source change 2" },
                { "event_id": 105, "source": "Microsoft-Windows-Kernel-Power", "time_created": "2026-12-27T08:00:00Z", "message": "Power source change 3" },
                { "event_id": 105, "source": "Microsoft-Windows-Kernel-Power", "time_created": "2026-12-27T07:00:00Z", "message": "Power source change 4" },
                { "event_id": 105, "source": "Microsoft-Windows-Kernel-Power", "time_created": "2026-12-27T06:00:00Z", "message": "Power source change 5" },
                { "event_id": 105, "source": "Microsoft-Windows-Kernel-Power", "time_created": "2026-12-27T05:00:00Z", "message": "Power source change 6" }
            ]
        }
        "#;

        let parsed = parse_probe_output(sample).expect("sample should parse");
        assert_eq!(parsed["power_source"], "Battery");
        assert_eq!(parsed["current_refresh_rate_hz"], 60);
        assert_eq!(parsed["gpus"].as_array().unwrap().len(), 2);
        assert!(parsed["gpus"][1]["current_refresh_rate_hz"].is_null());
        // Unlisted service filtered out.
        assert_eq!(parsed["vendor_services"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["vendor_services"][0]["name"], "LenovoVantageService");
        // Events capped at 5.
        assert_eq!(parsed["recent_power_events"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn maps_battery_status_codes_and_rejects_empty_output() {
        let ac = parse_probe_output(r#"{"battery":{"BatteryStatus":2}}"#).unwrap();
        assert_eq!(ac["power_source"], "AC");

        let unknown = parse_probe_output(r#"{"battery":{"BatteryStatus":7}}"#).unwrap();
        assert_eq!(unknown["power_source"], "Unknown");

        assert!(parse_probe_output("   ").is_err());
        assert!(parse_probe_output("not json").is_err());
    }
}

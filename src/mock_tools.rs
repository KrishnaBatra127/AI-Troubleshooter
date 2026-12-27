use serde_json::{json, Value};

/// Result of executing a mock tool inside the simulated Laptop Power Switcher environment.
#[derive(Debug, Clone)]
pub struct ToolExecutionResult {
    pub success: bool,
    pub output: Value,
}

/// Simulated ASUS laptop environment where Armoury Crate overrides refresh rate on battery.
#[derive(Debug, Clone)]
pub struct MockEnvironment {
    pub on_battery: bool,
    pub target_battery_refresh_hz: u32,
    pub armoury_crate_running: bool,
    pub current_refresh_rate_hz: u32,
    pub simulate_oem_revert: bool,
    revert_armed: bool,
}

impl Default for MockEnvironment {
    fn default() -> Self {
        Self {
            on_battery: true,
            target_battery_refresh_hz: 60,
            armoury_crate_running: true,
            current_refresh_rate_hz: 165,
            simulate_oem_revert: false,
            revert_armed: false,
        }
    }
}

impl MockEnvironment {
    pub fn with_oem_revert(mut self, enabled: bool) -> Self {
        self.simulate_oem_revert = enabled;
        self
    }

    /// Simulates background OEM software silently reverting the fix during the VERIFYING delay.
    pub fn tick_verify_delay(&mut self) -> Option<String> {
        if self.simulate_oem_revert && self.revert_armed {
            self.revert_armed = false;
            self.armoury_crate_running = true;
            if self.on_battery {
                self.current_refresh_rate_hz = 165;
            }
            return Some(
                "Simulated OEM revert: ArmouryCrateControlInterface restarted and restored 165Hz during verification window."
                    .to_string(),
            );
        }
        None
    }

    pub fn execute(&mut self, tool_name: &str, arguments: &Value) -> ToolExecutionResult {
        match tool_name {
            "get_power_environment" => self.get_power_environment(),
            "pause_vendor_service" => self.pause_vendor_service(arguments),
            "resume_vendor_service" => self.resume_vendor_service(arguments),
            other => ToolExecutionResult {
                success: false,
                output: json!({
                    "error": format!("unknown mock tool '{}'", other)
                }),
            },
        }
    }

    fn get_power_environment(&self) -> ToolExecutionResult {
        let override_active = self.on_battery && self.armoury_crate_running;
        let payload = json!({
            "app_name": "Laptop Power Switcher",
            "power_source": if self.on_battery { "Battery" } else { "AC" },
            "target_battery_refresh_hz": self.target_battery_refresh_hz,
            "current_refresh_rate_hz": self.current_refresh_rate_hz,
            "refresh_rate_label": format!("{}Hz", self.current_refresh_rate_hz),
            "refresh_rate_override_detected": override_active,
            "active_gpu": {
                "name": "NVIDIA GeForce RTX 4060 Laptop GPU",
                "igpu_name": "AMD Radeon 780M Graphics",
                "pnp_device_id": "PCI\\VEN_10DE&DEV_28E0&SUBSYS_14631043",
                "driver_version": "32.0.15.6614"
            },
            "vendor_services": [
                {
                    "name": "ArmouryCrateControlInterface",
                    "vendor": "ASUSTeK",
                    "status": if self.armoury_crate_running { "Running" } else { "Paused" },
                    "overriding_refresh_rate": override_active
                }
            ],
            "recent_events": [
                {
                    "event_id": 105,
                    "source": "Kernel-Power",
                    "message": "Power source change detected (AC -> Battery)."
                },
                {
                    "event_id": 10016,
                    "source": "DistributedCOM",
                    "message": "ArmouryCrateControlInterface requested display profile refresh (165Hz)."
                }
            ],
            // Synthetic PII/secrets included so redaction is visibly verifiable in --mock mode.
            "host_diagnostics": {
                "hostname": "LAPTOP-ASUS4060",
                "config_path": "C:\\Users\\arjun\\AppData\\Local\\LaptopPowerSwitcher\\state.json",
                "log_path": "C:\\Users\\arjun\\AppData\\Local\\LaptopPowerSwitcher\\switcher.log",
                "local_ip": "192.168.1.42",
                "user_sid": "S-1-5-21-3847291042-1928374650-5647382910-1001",
                "mac_address": "A4:B1:C2:D3:E4:F5",
                "user_email": "arjun.dev@example.com",
                "serial_number": "R8NRCX012345678",
                "telemetry_header": "Bearer sk-demo1234567890abcdef"
            }
        });

        ToolExecutionResult {
            success: true,
            output: payload,
        }
    }

    fn pause_vendor_service(&mut self, arguments: &Value) -> ToolExecutionResult {
        let service_name = arguments
            .get("service_name")
            .and_then(Value::as_str)
            .unwrap_or("ArmouryCrateControlInterface");

        if service_name != "ArmouryCrateControlInterface" {
            return ToolExecutionResult {
                success: false,
                output: json!({
                    "service_name": service_name,
                    "status": "error",
                    "message": format!("Service '{}' was not found or cannot be paused.", service_name)
                }),
            };
        }

        let previous_status = if self.armoury_crate_running {
            "Running"
        } else {
            "Paused"
        };
        let previous_hz = self.current_refresh_rate_hz;

        self.armoury_crate_running = false;
        if self.on_battery {
            self.current_refresh_rate_hz = self.target_battery_refresh_hz;
        }
        if self.simulate_oem_revert {
            self.revert_armed = true;
        }

        ToolExecutionResult {
            success: true,
            output: json!({
                "service_name": service_name,
                "previous_status": previous_status,
                "new_status": "Paused",
                "previous_refresh_rate_hz": previous_hz,
                "new_refresh_rate_hz": self.current_refresh_rate_hz,
                "note": "Simulated pause succeeded (no real Windows service modified)."
            }),
        }
    }

    fn resume_vendor_service(&mut self, arguments: &Value) -> ToolExecutionResult {
        let service_name = arguments
            .get("service_name")
            .and_then(Value::as_str)
            .unwrap_or("ArmouryCrateControlInterface");

        if service_name != "ArmouryCrateControlInterface" {
            return ToolExecutionResult {
                success: false,
                output: json!({
                    "service_name": service_name,
                    "status": "error",
                    "message": format!("Service '{}' was not found.", service_name)
                }),
            };
        }

        self.armoury_crate_running = true;
        if self.on_battery {
            self.current_refresh_rate_hz = 165;
        }

        ToolExecutionResult {
            success: true,
            output: json!({
                "service_name": service_name,
                "new_status": "Running",
                "new_refresh_rate_hz": self.current_refresh_rate_hz,
                "note": "Simulated service resume completed (rollback restored original state)."
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_and_resume_toggle_refresh_rate() {
        let mut env = MockEnvironment::default();
        let initial = env.execute("get_power_environment", &json!({}));
        assert_eq!(initial.output["current_refresh_rate_hz"], 165);

        let paused = env.execute(
            "pause_vendor_service",
            &json!({ "service_name": "ArmouryCrateControlInterface" }),
        );
        assert!(paused.success);

        let after_pause = env.execute("get_power_environment", &json!({}));
        assert_eq!(after_pause.output["current_refresh_rate_hz"], 60);
        assert_eq!(after_pause.output["refresh_rate_override_detected"], false);

        let resumed = env.execute(
            "resume_vendor_service",
            &json!({ "service_name": "ArmouryCrateControlInterface" }),
        );
        assert!(resumed.success);

        let after_resume = env.execute("get_power_environment", &json!({}));
        assert_eq!(after_resume.output["current_refresh_rate_hz"], 165);
    }
}

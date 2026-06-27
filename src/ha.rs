//! Home Assistant MQTT Integration
//!
//! This module provides the `HomeAssistant` struct which handles the registration
//! and update of inverter telemetry sensors in Home Assistant using its MQTT Discovery
//! protocol.

use crate::config::MqttConfig;
use crate::sma::TelemetryResult;
use anyhow::Result;
use rumqttc::{Client, MqttOptions, QoS};
use serde_json::json;

/// Handles integration with Home Assistant via MQTT Discovery (autodetection).
/// This struct manages the MQTT connection and provides methods to register sensors
/// and publish telemetry data in a format Home Assistant understands.
pub struct HomeAssistant {
    /// The MQTT client used for publishing messages.
    client: Client,
    /// The base topic prefix for state updates (e.g., "sma").
    topic_prefix: String,
    /// A unique identifier for the SMA inverter device.
    device_id: String,
    /// Device name for Home Assistant discovery.
    device_name: String,
    /// Manufacturer for Home Assistant discovery.
    manufacturer: String,
    /// Model for Home Assistant discovery.
    model: String,
}

impl HomeAssistant {
    /// Creates a new `HomeAssistant` instance and initializes the MQTT connection.
    ///
    /// # Arguments
    /// * `config` - MQTT configuration settings from `AppConfig`.
    /// * `device_id` - A unique string identifying the inverter (e.g., based on address or serial).
    /// * `manufacturer` - The manufacturer name (e.g., "SMA").
    /// * `model` - The model name of the inverter.
    ///
    /// # Errors
    /// Returns an error if the MQTT client cannot be initialized.
    pub fn new(
        config: &MqttConfig,
        device_id: &str,
        manufacturer: &str,
        model: &str,
    ) -> Result<Self> {
        let mut mqttoptions = MqttOptions::new(&config.client_id, &config.host, config.port);
        mqttoptions.set_keep_alive(std::time::Duration::from_secs(5));

        // Apply authentication if provided
        if let (Some(u), Some(p)) = (&config.username, &config.password) {
            mqttoptions.set_credentials(u, p);
        }

        let (client, mut connection) = Client::new(mqttoptions, 10);

        // Spawn a thread to handle MQTT connection events and keep the connection alive.
        std::thread::spawn(move || {
            let mut last_error = String::new();
            for notification in connection.iter() {
                match notification {
                    Ok(_) => {
                        if !last_error.is_empty() {
                            println!("MQTT connection established/restored.");
                            last_error.clear();
                        }
                    }
                    Err(e) => {
                        let err_str = format!("{:?}", e);
                        if err_str != last_error {
                            eprintln!("MQTT connection error: {}", err_str);
                            last_error = err_str;
                        }

                        // If authentication fails, exit the app immediately
                        if format!("{:?}", e).contains("NotAuthorized") {
                            eprintln!(
                                "FATAL: MQTT authentication failed. Please check your credentials in config.yml."
                            );
                            std::process::exit(1);
                        }

                        // Sleep briefly to avoid spinning fast on persistent connection errors
                        std::thread::sleep(std::time::Duration::from_secs(5));
                    }
                }
            }
        });

        Ok(Self {
            client,
            topic_prefix: config.topic_prefix.clone(),
            device_id: device_id.to_string(),
            device_name: format!("SMA {}", model),
            manufacturer: manufacturer.to_string(),
            model: model.to_string(),
        })
    }

    /// Registers the provided sensors with Home Assistant using MQTT Discovery.
    ///
    /// This method publishes a configuration JSON to the `homeassistant/sensor/` topic hierarchy,
    /// allowing Home Assistant to automatically discover and configure the entities.
    ///
    /// This includes setting appropriate `device_class` and `state_class` attributes on the
    /// discovery payload to ensure Home Assistant correctly interprets energy, power,
    /// and temperature metrics.
    ///
    /// # Arguments
    /// * `sensors` - A list of telemetry results to be registered as individual sensors.
    pub fn register_sensors(&mut self, sensors: &[TelemetryResult]) -> Result<()> {
        for sensor in sensors {
            // Sanitize the sensor name for use in topics, unique IDs, and JSON keys.
            let sensor_id = self.slugify(&sensor.name);

            // Standard Home Assistant discovery topic format: <discovery_prefix>/<component>/[<node_id>/]<object_id>/config
            // We use a flat structure for the object_id to ensure the entity_id is exactly as requested: sensor.sma_{serial}_{entityid}
            let discovery_id = format!("{}_{}", self.device_id, sensor_id);
            let discovery_topic = format!("homeassistant/sensor/{}/config", discovery_id);

            let (device_class, state_class) = self.determine_classes(sensor);

            let mut payload = json!({
                "name": format!("{}", sensor.name),
                "object_id": discovery_id,
                "state_topic": format!("{}/state", self.topic_prefix),
                "unit_of_measurement": sensor.unit,
                "value_template": format!("{{{{ value_json['{}'] }}}}", sensor_id),
                "unique_id": discovery_id,
                "device": {
                    "identifiers": [self.device_id],
                    "name": self.device_name,
                    "manufacturer": self.manufacturer,
                    "model": self.model
                }
            });

            if let Some(obj) = payload.as_object_mut() {
                if let Some(dc) = device_class {
                    obj.insert("device_class".to_string(), json!(dc));
                }
                if let Some(sc) = state_class {
                    obj.insert("state_class".to_string(), json!(sc));
                }
            }

            self.client
                .publish(discovery_topic, QoS::AtLeastOnce, true, payload.to_string())?;
        }
        Ok(())
    }

    /// Publishes a batch of telemetry results as a single JSON state update.
    ///
    /// The values are published to the configured state topic (e.g., `sma/state`).
    /// Home Assistant sensors use `value_template` to extract their specific value from this JSON.
    ///
    /// # Arguments
    /// * `results` - The list of telemetry values to publish.
    pub fn publish_state(&mut self, results: &[TelemetryResult]) -> Result<()> {
        let mut state = serde_json::Map::new();
        for res in results {
            // Ensure the key matches the sensor_id used during registration.
            state.insert(self.slugify(&res.name), json!(res.value));
        }

        let payload = serde_json::Value::Object(state).to_string();
        let topic = format!("{}/state", self.topic_prefix);

        self.client
            .publish(topic, QoS::AtLeastOnce, false, payload)?;
        Ok(())
    }

    /// Sanitizes a string for use as a Home Assistant technical identifier.
    /// Replaces spaces, dots, and dashes with underscores and converts to lowercase.
    fn slugify(&self, name: &str) -> String {
        name.replace([' ', '.', '-'], "_").to_lowercase()
    }

    /// Automatically determines the appropriate Home Assistant `device_class` and `state_class`
    /// for a given sensor based on its name and measurement unit.
    ///
    /// # Arguments
    /// * `sensor` - The telemetry sensor details.
    fn determine_classes(
        &self,
        sensor: &TelemetryResult,
    ) -> (Option<&'static str>, Option<&'static str>) {
        let name_lower = sensor.name.to_lowercase();
        let unit_trimmed = sensor.unit.trim();

        // Match based on unit or specific sensor names
        match unit_trimmed {
            "W" | "kW" => (Some("power"), Some("measurement")),
            "Wh" | "kWh" | "MWh" => (Some("energy"), Some("total_increasing")),
            "V" => (Some("voltage"), Some("measurement")),
            "A" => (Some("current"), Some("measurement")),
            "°C" | "°F" | "K" => (Some("temperature"), Some("measurement")),
            "Hz" => (Some("frequency"), Some("measurement")),
            "h" => {
                if name_lower.contains("total") || name_lower.contains("on") {
                    (Some("duration"), Some("total_increasing"))
                } else {
                    (Some("duration"), Some("measurement"))
                }
            }
            _ => {
                // Try fallback matching on name if unit is not standard
                if name_lower.contains("temp") {
                    (Some("temperature"), Some("measurement"))
                } else if name_lower.contains("energy") || name_lower == "e-total" {
                    (Some("energy"), Some("total_increasing"))
                } else if name_lower.contains("power") || name_lower == "pac" {
                    (Some("power"), Some("measurement"))
                } else {
                    (None, None)
                }
            }
        }
    }
}

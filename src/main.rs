//! YASDI Rust Implementation
//!
//! A native Rust implementation of the SMANet protocol for communicating with SMA inverters.
//! This application reads telemetry data and publishes it to Home Assistant via MQTT.

use anyhow::Result;
use clap::Parser;
use std::sync::{Arc, Mutex};

mod config;
mod ha;
mod serial;
mod sma;

use config::AppConfig;
use ha::HomeAssistant;
use serial::SmaSerial;
use sma::SmaComm;

/// Command line arguments for the YASDI Rust implementation.
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to the configuration file
    #[arg(short, long, default_value = "config.yml")]
    config: std::path::PathBuf,

    /// Show device information and exit
    #[arg(short, long)]
    info: bool,

    /// Print all available spot values and exit
    #[arg(short, long)]
    spot: bool,

    /// Read a specific value by its name and exit
    #[arg(short, long)]
    read: Option<String>,
}

/// Entry point for the YASDI Rust implementation.
/// Loads configuration, initializes serial communication, and retrieves inverter telemetry.
fn main() -> Result<()> {
    // 1. Parse command line arguments
    let args = Args::parse();

    // 2. Load application configuration
    let config = AppConfig::load(&args.config)?;

    println!("Using configuration from: {}", args.config.display());
    println!(
        "Using serial port: {} at {} baud",
        config.serial.port, config.serial.baud_rate
    );

    // 2. Initialize the serial port via our wrapper
    let serial = SmaSerial::open(&config.serial.port, config.serial.baud_rate)?;
    let shared_serial = Arc::new(Mutex::new(serial));

    // 3. Initialize SMA communication handler with the shared serial port
    let mut sma = SmaComm::new(shared_serial);

    // 4. Discover inverter and prepare channel dictionary
    println!("Discovering inverter...");
    let inverter_addr = sma.discover_inverter()?;

    // Attempt to get a more descriptive model name
    let model_name = match sma.get_model_name() {
        Ok(model) => model,
        Err(e) => {
            let fallback = sma
                .get_device_name()
                .unwrap_or_else(|| "Inverter".to_string());
            if config.debug() {
                eprintln!("Debug: Failed to get model name: {}", e);
            }
            fallback
        }
    };

    println!("\n--- Device Information ---");
    println!("Address: {:04X}", inverter_addr);
    if let Some(susy_id) = sma.get_susy_id() {
        println!("WR ID:   WR{}", susy_id);
        println!("SusyID:  {} ({:04X})", susy_id, susy_id);
    }
    if let Some(serial) = sma.get_device_serial() {
        println!("Serial:  {}", serial);
    }
    if let Some(name) = sma.get_device_name() {
        println!("Type:    {}", name);
    }
    println!("Model:   {}", model_name);
    println!("--------------------------\n");

    if args.info {
        return Ok(());
    }

    // Always try to load/refresh dictionary using the directory from config
    sma.load_dictionary(config.dictionary.path.as_deref())?;

    if args.spot {
        println!("\n--- Current Spot Values ---");
        let results = sma.get_all_spot_values()?;
        for res in results {
            if let Some(status) = &res.status {
                println!("{:<20}: {}", res.name, status);
            } else {
                println!("{:<20}: {:>10.2} {}", res.name, res.value, res.unit);
            }
        }
        println!("---------------------------\n");
        return Ok(());
    }

    if let Some(target) = args.read {
        let results = sma.get_telemetry(&[&target])?;
        if let Some(res) = results.iter().find(|r| r.name == target) {
            if let Some(status) = &res.status {
                println!("{}: {}", res.name, status);
            } else {
                println!("{}: {:.2} {}", res.name, res.value, res.unit);
            }
        } else {
            println!("Value '{}' not found or returned no data.", target);
        }
        return Ok(());
    }

    // 5. Initialize Home Assistant MQTT client
    println!(
        "Connecting to MQTT and registering sensors for {}...",
        model_name
    );
    let device_id = sma
        .get_device_serial()
        .map(|serial| format!("sma_{}", serial))
        .unwrap_or_else(|| format!("sma_{:04X}", inverter_addr));

    let mut ha = HomeAssistant::new(
        &config.mqtt,
        &device_id,
        "SMA Solar Technology",
        &model_name,
    )?;

    // 6. Main telemetry loop
    println!("Starting telemetry loop (5s interval). Press Ctrl+C to stop.");
    let mut registered = false;
    let mut last_alive_print = chrono::Local::now();

    // Prepare target channels from configuration
    let targets: Vec<&str> = config
        .telemetry
        .channels
        .iter()
        .map(|s| s.as_str())
        .collect();

    loop {
        // Request specific telemetry data from configuration
        match sma.get_telemetry(&targets) {
            Ok(results) => {
                if !registered {
                    println!("Registering sensors with Home Assistant...");
                    if let Err(e) = ha.register_sensors(&results) {
                        eprintln!("Failed to register sensors: {}", e);
                    } else {
                        registered = true;
                    }
                }

                // Display results only if debug is enabled
                if config.debug() {
                    println!(
                        "\n--- Inverter Telemetry ({}) ---",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                    );
                    for res in &results {
                        if let Some(status) = &res.status {
                            println!("{:<12}: {}", res.name, status);
                        } else {
                            println!("{:<12}: {:>10.2} {}", res.name, res.value, res.unit);
                        }
                    }
                    println!("--------------------------\n");
                }

                // Publish to Home Assistant
                if let Err(e) = ha.publish_state(&results) {
                    eprintln!("Failed to publish MQTT state: {}", e);
                }
            }
            Err(e) => {
                eprintln!("Failed to fetch telemetry: {}", e);
            }
        }

        // Periodic "alive" message if debug is disabled (every hour)
        if !config.debug() {
            let now = chrono::Local::now();
            if now.signed_duration_since(last_alive_print).num_hours() >= 1 {
                println!("alive ({})", now.format("%Y-%m-%d %H:%M:%S"));
                last_alive_print = now;
            }
        }

        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

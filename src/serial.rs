use anyhow::{Context, Result};
use serialport::SerialPort;
use std::io::{Read, Write};
use std::time::Duration;

/// A wrapper around the serial port to provide a cleaner interface for SMA communication.
pub struct SmaSerial {
    port: Box<dyn SerialPort>,
}

impl SmaSerial {
    /// Opens a new serial port with the specified settings.
    pub fn open(port_name: &str, baud_rate: u32) -> Result<Self> {
        let port = serialport::new(port_name, baud_rate)
            .timeout(Duration::from_millis(5000))
            .open()
            .context(format!("Failed to open serial port {}", port_name))?;

        Ok(Self { port })
    }
}

// Forward Read and Write traits to the inner port
impl Read for SmaSerial {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.port.read(buf)
    }
}

impl Write for SmaSerial {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.port.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.port.flush()
    }
}

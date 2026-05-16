use crate::serial::SmaSerial;
use anyhow::{Context, Result};
use crc::{CRC_16_IBM_SDLC, Crc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

/// Synchronization byte for HDLC framing.
pub const HDLC_SYNC: u8 = 0x7E;
/// Escape byte for HDLC framing.
pub const HDLC_ESC: u8 = 0x7D;
/// Protocol ID for SMANet (SMA Data 1) over PPP.
pub const PROT_PPP_SMADATA1: u16 = 0x4041;

/// Command ID for searching devices on the network.
pub const CMD_SEARCH_DEV: u8 = 0x06;
/// Command ID for retrieving channel information (dictionary).
pub const CMD_GET_CINFO: u8 = 0x09;
/// Command ID for retrieving channel data (telemetry).
pub const CMD_GET_DATA: u8 = 11;
/// Command ID for requesting a data update (sampling) from the inverter.
pub const CMD_SAMPLE: u8 = 10;
/// Command ID for retrieving device version/info.
pub const CMD_GET_VERSION: u8 = 0x01;
/// Command ID for retrieving network address and device type.
pub const CMD_GET_NET_ADDR: u8 = 0x02;
/// Command ID for retrieving unit designation/model.
pub const CMD_GET_UNIT: u8 = 0x08;

/// Mask bit for analog channels.
pub const CH_ANALOG: u16 = 0x0001;
/// Mask bit for digital channels.
pub const CH_DIGITAL: u16 = 0x0002;
/// Mask bit for counter channels.
pub const CH_COUNTER: u16 = 0x0004;
/// Mask bit for status/enum channels.
pub const CH_STATUS: u16 = 0x0008;
/// Mask bit for spot value channels.
pub const CH_SPOT: u16 = 0x0800;

const CRC_ALGO: Crc<u16> = Crc::<u16>::new(&CRC_16_IBM_SDLC);

/// Calculates the Frame Check Sequence (FCS) for a given data slice using CRC-16-IBM-SDLC.
pub fn calc_fcs(data: &[u8]) -> u16 {
    CRC_ALGO.checksum(data)
}

/// Represents a single channel definition from the inverter.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Channel {
    /// Local channel index.
    pub index: u8,
    /// Human-readable channel name.
    pub name: String,
    /// Measurement unit (e.g., W, kWh, V).
    pub unit: String,
    /// Channel type bitmask.
    pub c_type: u16,
    /// Native data type.
    pub n_type: u16,
    /// Scaling gain factor.
    pub gain: f32,
    /// Value offset.
    pub offset: f32,
    /// Mapping of numeric values to status strings (for Digital channels).
    pub statuses: Vec<String>,
}

/// Represents a single SMA SMANet (SMA Data 1) packet.
pub struct SmaNetPacket {
    /// Source address of the packet.
    pub src: u16,
    /// Destination address of the packet.
    pub dst: u16,
    /// Control byte (e.g., for broadcast flags).
    pub ctrl: u8,
    /// Packet counter (used for fragmentation and flow control).
    pub pkt_cnt: u8,
    /// SMANet command ID.
    pub cmd: u8,
    /// Payload data.
    pub data: Vec<u8>,
}

impl SmaNetPacket {
    /// Encodes the packet into a byte vector, including HDLC framing and escaping.
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        // HDLC Addr and Ctrl (fixed for PPP)
        payload.push(0xFF);
        payload.push(0x03);
        // Protocol ID
        payload.extend_from_slice(&PROT_PPP_SMADATA1.to_be_bytes());
        // SMANet Header
        payload.extend_from_slice(&self.src.to_le_bytes());
        payload.extend_from_slice(&self.dst.to_le_bytes());
        payload.push(self.ctrl);
        payload.push(self.pkt_cnt);
        payload.push(self.cmd);
        // Data
        payload.extend_from_slice(&self.data);

        // FCS calculation (on payload before escaping)
        let fcs = calc_fcs(&payload);
        payload.extend_from_slice(&fcs.to_le_bytes());

        // Escape and wrap with SYNC
        let mut result = Vec::new();
        result.push(HDLC_SYNC);
        for &b in &payload {
            if b == HDLC_SYNC || b == HDLC_ESC {
                result.push(HDLC_ESC);
                result.push(b ^ 0x20);
            } else {
                result.push(b);
            }
        }
        result.push(HDLC_SYNC);
        result
    }

    /// Decodes a raw HDLC-framed buffer into an `SmaNetPacket`.
    /// Handles unescaping and FCS verification.
    pub fn decode(buffer: &[u8]) -> Result<Self> {
        if buffer.len() < 4 || buffer[0] != HDLC_SYNC || *buffer.last().unwrap() != HDLC_SYNC {
            anyhow::bail!("Invalid HDLC frame");
        }

        let mut unescaped = Vec::new();
        let mut i = 1;
        while i < buffer.len() - 1 {
            if buffer[i] == HDLC_ESC {
                i += 1;
                unescaped.push(buffer[i] ^ 0x20);
            } else {
                unescaped.push(buffer[i]);
            }
            i += 1;
        }

        if unescaped.len() < 12 {
            anyhow::bail!("Packet too short");
        }

        // Verify FCS
        let received_fcs = u16::from_le_bytes([
            unescaped[unescaped.len() - 2],
            unescaped[unescaped.len() - 1],
        ]);
        let calculated_fcs = calc_fcs(&unescaped[..unescaped.len() - 2]);
        if received_fcs != calculated_fcs {
            anyhow::bail!(
                "FCS mismatch: received {:04X}, calculated {:04X}",
                received_fcs,
                calculated_fcs
            );
        }

        let src = u16::from_le_bytes([unescaped[4], unescaped[5]]);
        let dst = u16::from_le_bytes([unescaped[6], unescaped[7]]);
        let ctrl = unescaped[8];
        let pkt_cnt = unescaped[9];
        let cmd = unescaped[10];
        let data = unescaped[11..unescaped.len() - 2].to_vec();

        Ok(SmaNetPacket {
            src,
            dst,
            ctrl,
            pkt_cnt,
            cmd,
            data,
        })
    }
}

/// Represents a successfully retrieved telemetry value.
pub struct TelemetryResult {
    /// Human-readable channel name.
    pub name: String,
    /// Processed numeric value.
    pub value: f32,
    /// Formatted string value (for status channels).
    pub status: Option<String>,
    /// Measurement unit.
    pub unit: String,
}

/// Handles communication with SMA inverters over a serial port.
pub struct SmaComm {
    port: Arc<Mutex<SmaSerial>>,
    inverter_addr: Option<u16>,
    device_name: Option<String>,
    device_serial: Option<u32>,
    susy_id: Option<u16>,
    dictionary: Vec<Channel>,
}

/// Helper to map SusyIDs to human-readable model names.
struct ModelMapper;

impl ModelMapper {
    /// Returns a friendly model name for a given SusyID and serial number.
    pub fn get_name(susy_id: u16, serial: u32) -> Option<&'static str> {
        match susy_id {
            // Sunny Boy HF series (A877 / 43127)
            43127 | 168 => {
                // Serial prefix mapping for HF series
                let prefix = serial / 100_000_000;
                match prefix {
                    11 => Some("Sunny Boy 2000HF-30"),
                    13 => Some("Sunny Boy 2500HF-30"),
                    15 => Some("Sunny Boy 3000HF-30"),
                    _ => Some("Sunny Boy 2000HF/2500HF/3000HF"),
                }
            }
            // Sunny Boy TL-20 series
            231 => Some("Sunny Boy 3000TL/4000TL/5000TL-20"),
            // Older Sunny Boy series
            125 => Some("Sunny Boy 1100/1700/2500"),
            // Sunny Tripower series
            177 => Some("Sunny Tripower 8000/10000/12000/15000/17000TL-10"),
            // Add more mappings here as discovered
            _ => None,
        }
    }
}

impl SmaComm {
    /// Creates a new SmaComm instance using the provided shared serial port.
    pub fn new(port: Arc<Mutex<SmaSerial>>) -> Self {
        Self {
            port,
            inverter_addr: None,
            device_name: None,
            device_serial: None,
            susy_id: None,
            dictionary: Vec::new(),
        }
    }

    /// Performs device discovery on the network and returns the address of the first responding inverter.
    pub fn discover_inverter(&mut self) -> Result<u16> {
        let discovery = SmaNetPacket {
            src: 0x0000,
            dst: 0x0000,
            ctrl: 0x80, // Broadcast
            pkt_cnt: 0x00,
            cmd: CMD_SEARCH_DEV,
            data: vec![],
        };

        let mut port = self.port.lock().unwrap();
        port.write_all(&discovery.encode())?;

        let mut read_buf = [0u8; 1024];
        let mut full_buf = Vec::new();

        let addr = loop {
            let n = port.read(&mut read_buf)?;
            full_buf.extend_from_slice(&read_buf[..n]);

            if let Some(start) = full_buf.iter().position(|&b| b == HDLC_SYNC) {
                if let Some(end) = full_buf[start + 1..].iter().position(|&b| b == HDLC_SYNC) {
                    let frame = &full_buf[start..start + end + 2];
                    match SmaNetPacket::decode(frame) {
                        Ok(packet) => {
                            println!("Found inverter at address: {:04X}", packet.src);
                            // Parse serial and name if present in discovery response
                            if packet.data.len() >= 6 {
                                let susy_id = u16::from_le_bytes([packet.data[0], packet.data[1]]);
                                let serial = u32::from_le_bytes([
                                    packet.data[2],
                                    packet.data[3],
                                    packet.data[4],
                                    packet.data[5],
                                ]);
                                let name = String::from_utf8_lossy(&packet.data[6..])
                                    .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                                    .to_string();
                                self.susy_id = Some(susy_id);
                                self.device_serial = Some(serial);
                                self.device_name = Some(name);
                            }
                            break packet.src;
                        }
                        Err(_) => {
                            full_buf.drain(..start + end + 2);
                        }
                    }
                }
            }
        };
        self.inverter_addr = Some(addr);
        Ok(addr)
    }

    /// Returns the name of the discovered device.
    pub fn get_device_name(&self) -> Option<String> {
        self.device_name.clone()
    }

    /// Returns the serial number of the discovered device.
    pub fn get_device_serial(&self) -> Option<u32> {
        self.device_serial
    }

    /// Returns the SusyID (System ID) of the discovered device.
    pub fn get_susy_id(&self) -> Option<u16> {
        self.susy_id
    }

    /// Requests a more descriptive model/unit name from the inverter.
    pub fn get_model_name(&mut self) -> Result<String> {
        let addr = self.inverter_addr.context("Inverter not discovered yet")?;

        // 1. Try mapping from SusyID and Serial first (most reliable friendly name)
        if let (Some(id), Some(sn)) = (self.susy_id, self.device_serial) {
            if let Some(name) = ModelMapper::get_name(id, sn) {
                return Ok(name.to_string());
            }
        }

        // 2. Try CMD_GET_NET_ADDR (0x02) which often contains a model string
        let model = self.query_device_info(addr, CMD_GET_NET_ADDR, 8)?;
        if !model.is_empty() && model != "Unknown" && !model.chars().all(|c| c == '0' || c == '\0')
        {
            return Ok(model);
        }

        // Fallback to CMD_GET_UNIT (0x08)
        let model = self.query_device_info(addr, CMD_GET_UNIT, 0)?;
        if !model.is_empty() {
            return Ok(model);
        }

        // Fallback to CMD_GET_VERSION (0x01)
        let model = self.query_device_info(addr, CMD_GET_VERSION, 0)?;
        if !model.is_empty() && model.len() > 4 {
            return Ok(model);
        }

        Ok(self
            .device_name
            .clone()
            .unwrap_or_else(|| "Unknown".to_string()))
    }

    /// Internal helper to query device info using a specific command and offset.
    fn query_device_info(&mut self, addr: u16, cmd: u8, offset: usize) -> Result<String> {
        let packet = self.execute_command(
            addr,
            cmd,
            vec![],
            0x00, // No specific packet count needed for info
        )?;

        if packet.data.len() > offset {
            let s = String::from_utf8_lossy(&packet.data[offset..])
                .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                .to_string();
            Ok(s)
        } else {
            Ok(String::new())
        }
    }

    /// Internal helper to execute a command and wait for the response.
    /// Handles the request-response loop and timeout.
    fn execute_command(
        &mut self,
        addr: u16,
        cmd: u8,
        data: Vec<u8>,
        pkt_cnt: u8,
    ) -> Result<SmaNetPacket> {
        let request = SmaNetPacket {
            src: 0x0000,
            dst: addr,
            ctrl: 0x00,
            pkt_cnt,
            cmd,
            data,
        };

        let mut port = self.port.lock().unwrap();
        port.write_all(&request.encode())?;

        let mut read_buf = [0u8; 1024];
        let mut full_buf = Vec::new();
        let start_time = std::time::Instant::now();

        loop {
            if start_time.elapsed().as_secs() > 5 {
                anyhow::bail!("Timeout waiting for response to command {:02X}", cmd);
            }

            let n = port.read(&mut read_buf)?;
            if n == 0 {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            full_buf.extend_from_slice(&read_buf[..n]);

            while let Some(start) = full_buf.iter().position(|&b| b == HDLC_SYNC) {
                if let Some(end) = full_buf[start + 1..].iter().position(|&b| b == HDLC_SYNC) {
                    let frame = &full_buf[start..start + end + 2];
                    if let Ok(p) = SmaNetPacket::decode(frame) {
                        // The inverter might respond with the same command ID
                        if p.cmd == cmd {
                            return Ok(p);
                        }
                    }
                    full_buf.drain(..start + end + 2);
                } else {
                    break;
                }
            }
        }
    }

    /// Loads the channel dictionary from a local file or fetches it from the inverter if necessary.
    /// The filename is automatically generated based on the SusyID (e.g., WR43127.json).
    pub fn load_dictionary(&mut self, dict_dir: Option<&str>) -> Result<()> {
        let addr = self.inverter_addr.context("Inverter not discovered yet")?;
        let susy_id = self
            .susy_id
            .context("SusyID not available (discovery must run first)")?;

        let filename = format!("WR{}.json", susy_id);
        let dir = dict_dir.unwrap_or(".");
        let full_path = std::path::Path::new(dir).join(filename);
        let path_str = full_path.to_string_lossy();

        self.dictionary = self.fetch_dictionary(addr, &path_str)?;
        Ok(())
    }

    /// Requests all available spot value measurements from the inverter.
    pub fn get_all_spot_values(&mut self) -> Result<Vec<TelemetryResult>> {
        let addr = self.inverter_addr.context("Inverter not discovered yet")?;
        let mut results = Vec::new();
        // Request all relevant spot value masks
        let target_masks = [0x0901u16, 0x0902u16, 0x0908u16, 0x0904u16];

        // 1. Send a single sample command (0x0A) for the first mask.
        // In most SMANet inverters, this triggers a global register refresh for all spot values.
        if let Some(&first_mask) = target_masks.first() {
            let mut sample_data = Vec::new();
            sample_data.extend_from_slice(&first_mask.to_le_bytes());
            sample_data.push(0x00);
            // Use a short timeout and ignore result as sampling is often fast but ACK can be delayed.
            let _ = self.execute_command(addr, CMD_SAMPLE, sample_data, 0x00);
        }

        for mask in target_masks {
            let mut request_data = Vec::new();
            request_data.extend_from_slice(&mask.to_le_bytes());
            request_data.push(0x00); // Start at channel index 0

            // 2. Request the actual data (0x0B)
            let packet = self.execute_command(addr, CMD_GET_DATA, request_data, 0x00)?;

            let (new_vals, _, _) = self.extract_telemetry_internal(&packet.data, None);
            results.extend(new_vals);
        }

        Ok(results)
    }

    /// Requests telemetry data for specific channel names from the inverter.
    pub fn get_telemetry(&mut self, targets: &[&str]) -> Result<Vec<TelemetryResult>> {
        let addr = self.inverter_addr.context("Inverter not discovered yet")?;
        let mut results = Vec::new();
        // Request analog, spot value, digital, and status masks
        let target_masks = [0x0901u16, 0x0902u16, 0x0908u16, 0x0904u16];

        // 1. Send a single sample command (0x0A) to trigger a refresh
        if let Some(&first_mask) = target_masks.first() {
            let mut sample_data = Vec::new();
            sample_data.extend_from_slice(&first_mask.to_le_bytes());
            sample_data.push(0x00);
            let _ = self.execute_command(addr, CMD_SAMPLE, sample_data, 0x00);
        }

        for mask in target_masks {
            let mut request_data = Vec::new();
            request_data.extend_from_slice(&mask.to_le_bytes());
            request_data.push(0x00); // Start at channel index 0

            // 2. Request the actual data (0x0B)
            let packet = self.execute_command(addr, CMD_GET_DATA, request_data, 0x00)?;

            let (new_vals, _, _) = self.extract_telemetry_internal(&packet.data, Some(targets));
            results.extend(new_vals);
        }

        Ok(results)
    }

    /// Internal helper to extract telemetry values from a response packet.
    fn extract_telemetry_internal(
        &self,
        data: &[u8],
        targets: Option<&[&str]>,
    ) -> (Vec<TelemetryResult>, u8, Vec<String>) {
        if data.len() < 5 {
            return (vec![], 0, vec![]);
        }
        let mask = u16::from_le_bytes([data[0], data[1]]);
        let start_index = data[2];
        let mut offset = 5;
        if mask & CH_SPOT != 0 {
            if data.len() < 13 {
                return (vec![], 0, vec![]);
            }
            offset = 13;
        }

        let filtered_channels: Vec<&Channel> = self
            .dictionary
            .iter()
            .filter(|c| c.c_type == mask) // Match exact mask (e.g. 0x0901)
            .collect();

        let mut found = Vec::new();
        let mut names_found = Vec::new();
        let mut chan_pos = start_index as usize;
        let mut count_in_packet = 0;

        while offset < data.len() && chan_pos < filtered_channels.len() {
            let channel = filtered_channels[chan_pos];
            names_found.push(channel.name.clone());

            let is_digital =
                (channel.c_type & CH_DIGITAL != 0) || (channel.c_type & CH_STATUS != 0);

            let n_form = channel.n_type & 0x0F;
            let val_size = match n_form {
                0x00 => 1, // CH_BYTE
                0x01 => 2, // CH_WORD
                0x02 => 4, // CH_DWORD
                0x04 => 4, // CH_FLOAT4
                _ => 4,
            };

            let (raw_val_u32, raw_val_f32, bytes_read) = if offset + val_size <= data.len() {
                let (u, f) = match n_form {
                    0x00 => {
                        let v = data[offset] as u32;
                        (v, v as f32)
                    }
                    0x01 => {
                        let v = u16::from_le_bytes([data[offset], data[offset + 1]]) as u32;
                        (v, v as f32)
                    }
                    0x02 => {
                        let v = u32::from_le_bytes([
                            data[offset],
                            data[offset + 1],
                            data[offset + 2],
                            data[offset + 3],
                        ]);
                        (v, v as f32)
                    }
                    0x04 => {
                        let fv = f32::from_le_bytes([
                            data[offset],
                            data[offset + 1],
                            data[offset + 2],
                            data[offset + 3],
                        ]);
                        (fv as u32, fv)
                    }
                    _ => {
                        let v = u32::from_le_bytes([
                            data[offset],
                            data[offset + 1],
                            data[offset + 2],
                            data[offset + 3],
                        ]);
                        (v, v as f32)
                    }
                };
                (u, f, val_size)
            } else {
                (0, 0.0, 0)
            };

            if bytes_read > 0 {
                if targets.is_none() || targets.unwrap().contains(&channel.name.as_str()) {
                    let value = if is_digital {
                        raw_val_f32
                    } else {
                        raw_val_f32 * channel.gain + channel.offset
                    };

                    let status = if is_digital {
                        channel.statuses.get(raw_val_u32 as usize).cloned()
                    } else {
                        None
                    };

                    found.push(TelemetryResult {
                        name: channel.name.clone(),
                        value,
                        status,
                        unit: channel.unit.replace("grdC", "°C"),
                    });
                }
                offset += bytes_read;
                chan_pos += 1;
                count_in_packet += 1;
            } else {
                break;
            }
        }
        (found, count_in_packet, names_found)
    }

    /// Internal helper to retrieve the channel dictionary.
    fn fetch_dictionary(&mut self, inverter_addr: u16, dict_path: &str) -> Result<Vec<Channel>> {
        if let Ok(data) = fs::read_to_string(dict_path) {
            println!("Loading dictionary from file: {}", dict_path);
            return Ok(serde_json::from_str(&data)?);
        }

        println!("Requesting dictionary from inverter (this may take a few seconds)...");
        let mut full_data = Vec::new();
        let mut next_pkt_cnt = 0u8;

        loop {
            let packet =
                self.execute_command(inverter_addr, CMD_GET_CINFO, vec![], next_pkt_cnt)?;

            full_data.extend_from_slice(&packet.data);
            if packet.pkt_cnt == 0 {
                break;
            }
            next_pkt_cnt = packet.pkt_cnt;
        }

        let channels = self.parse_dictionary_data(&full_data);
        fs::write(dict_path, serde_json::to_string_pretty(&channels)?)?;
        Ok(channels)
    }

    /// Internal helper to parse raw binary dictionary data.
    fn parse_dictionary_data(&self, data: &[u8]) -> Vec<Channel> {
        let mut channels = Vec::new();
        let mut pos = 0;
        while pos + 23 <= data.len() {
            let index = data[pos];
            let c_type = u16::from_le_bytes([data[pos + 1], data[pos + 2]]);
            let n_type = u16::from_le_bytes([data[pos + 3], data[pos + 4]]);
            let name_bytes = &data[pos + 7..pos + 23];
            let name = String::from_utf8_lossy(name_bytes)
                .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                .to_string();
            pos += 23;

            let mut unit = String::new();
            let mut gain = 1.0f32;
            let mut offset = 0.0f32;
            let mut statuses = Vec::new();

            if c_type & CH_ANALOG != 0 {
                if pos + 16 <= data.len() {
                    unit = String::from_utf8_lossy(&data[pos..pos + 8])
                        .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                        .replace("grdC", "°C");
                    gain = f32::from_le_bytes([
                        data[pos + 8],
                        data[pos + 9],
                        data[pos + 10],
                        data[pos + 11],
                    ]);
                    offset = f32::from_le_bytes([
                        data[pos + 12],
                        data[pos + 13],
                        data[pos + 14],
                        data[pos + 15],
                    ]);
                    pos += 16;
                }
            } else if c_type & CH_DIGITAL != 0 {
                // Digital channels have exactly 2 status strings of 16 bytes each
                for i in 0..2 {
                    let s_pos = pos + (i * 16);
                    if s_pos + 16 <= data.len() {
                        let s = String::from_utf8_lossy(&data[s_pos..s_pos + 16])
                            .replace('\0', "")
                            .trim()
                            .to_string();
                        statuses.push(s);
                    }
                }
                pos += 32;
            } else if c_type & CH_COUNTER != 0 {
                if pos + 12 <= data.len() {
                    unit = String::from_utf8_lossy(&data[pos..pos + 8])
                        .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                        .to_string();
                    gain = f32::from_le_bytes([
                        data[pos + 8],
                        data[pos + 9],
                        data[pos + 10],
                        data[pos + 11],
                    ]);
                    pos += 12;
                }
            } else if c_type & CH_STATUS != 0 {
                if pos + 2 <= data.len() {
                    let size_states = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                    pos += 2;
                    if pos + size_states <= data.len() {
                        let mut current_string = String::new();
                        for i in 0..size_states {
                            let b = data[pos + i];
                            if b == 0 {
                                statuses.push(current_string.trim().to_string());
                                current_string.clear();
                            } else {
                                current_string.push(b as char);
                            }
                        }
                        if !current_string.is_empty() {
                            statuses.push(current_string.trim().to_string());
                        }
                        pos += size_states;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            } else {
                // Unknown type - break to avoid scrambling further
                break;
            }

            channels.push(Channel {
                index,
                name,
                unit,
                c_type,
                n_type,
                gain,
                offset,
                statuses,
            });
        }
        channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_yasdi_crc() {
        let payload = vec![
            0xFF, 0x03, 0x40, 0x41, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x06,
        ];
        let checksum = calc_fcs(&payload);
        assert_eq!(checksum, 0xC0D7);
    }
}

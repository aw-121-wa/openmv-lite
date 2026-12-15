use crate::state::{now_ts_ms, FrameData};
use crate::usbdbg::UsbDbgError;
use image::ImageFormat;
use serialport::{ClearBuffer, SerialPort};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, Instant};

// OpenMV Protocol V2 constants (matching official openmv-python / OpenMV v5.0+)
const SYNC_WORD: u16 = 0xD5AA;
const HEADER_SIZE: usize = 10;
const CRC32_SIZE: usize = 4;
const MIN_PAYLOAD_SIZE: usize = 52;
const PREFERRED_MAX_PAYLOAD: usize = 4096;
const PACKET_TIMEOUT: Duration = Duration::from_millis(800);

// Packet flags
const FLAG_ACK: u8 = 1 << 0;
const FLAG_NAK: u8 = 1 << 1;
const FLAG_RTX: u8 = 1 << 2;
const FLAG_ACK_REQ: u8 = 1 << 3;
const FLAG_FRAGMENT: u8 = 1 << 4;
const FLAG_EVENT: u8 = 1 << 5;

// Status codes
const STATUS_BUSY: u16 = 0x04;
const STATUS_CHECKSUM: u16 = 0x05;
const STATUS_SEQUENCE: u16 = 0x06;
const STATUS_TIMEOUT: u16 = 0x03;

// Opcodes
const OP_PROTO_SYNC: u8 = 0x00;
const OP_PROTO_GET_CAPS: u8 = 0x01;
const OP_PROTO_SET_CAPS: u8 = 0x02;
const OP_PROTO_VERSION: u8 = 0x04;
const OP_SYS_RESET: u8 = 0x10;
const OP_SYS_BOOT: u8 = 0x11;
const OP_CHANNEL_LIST: u8 = 0x20;
const OP_CHANNEL_POLL: u8 = 0x21;
const OP_CHANNEL_LOCK: u8 = 0x22;
const OP_CHANNEL_UNLOCK: u8 = 0x23;
const OP_CHANNEL_SIZE: u8 = 0x25;
const OP_CHANNEL_READ: u8 = 0x26;
const OP_CHANNEL_WRITE: u8 = 0x27;
const OP_CHANNEL_IOCTL: u8 = 0x28;

// Channel IOCTLs
const IOCTL_STDIN_STOP: u32 = 0x01;
const IOCTL_STDIN_EXEC: u32 = 0x02;
const IOCTL_STDIN_RESET: u32 = 0x03;
const IOCTL_STREAM_CTRL: u32 = 0x00;
const IOCTL_STREAM_RAW_CTRL: u32 = 0x01;

// Event types
const EVENT_CHANNEL_REGISTERED: u16 = 0x00;
const EVENT_SOFT_REBOOT: u16 = 0x02;

// Pixel formats (Protocol V2 stream header)
const PIXFORMAT_GRAYSCALE: u32 = 0x0802_0001;
const PIXFORMAT_RGB565: u32 = 0x0C03_0002;
const PIXFORMAT_JPEG: u32 = 0x0606_0000;

// CRC-16 lookup table (polynomial 0xF94F)
const CRC16_TABLE: [u16; 256] = [
    0x0000, 0xF94F, 0x0BD1, 0xF29E, 0x17A2, 0xEEED, 0x1C73, 0xE53C,
    0x2F44, 0xD60B, 0x2495, 0xDDDA, 0x38E6, 0xC1A9, 0x3337, 0xCA78,
    0x5E88, 0xA7C7, 0x5559, 0xAC16, 0x492A, 0xB065, 0x42FB, 0xBBB4,
    0x71CC, 0x8883, 0x7A1D, 0x8352, 0x666E, 0x9F21, 0x6DBF, 0x94F0,
    0xBD10, 0x445F, 0xB6C1, 0x4F8E, 0xAAB2, 0x53FD, 0xA163, 0x582C,
    0x9254, 0x6B1B, 0x9985, 0x60CA, 0x85F6, 0x7CB9, 0x8E27, 0x7768,
    0xE398, 0x1AD7, 0xE849, 0x1106, 0xF43A, 0x0D75, 0xFFEB, 0x06A4,
    0xCCDC, 0x3593, 0xC70D, 0x3E42, 0xDB7E, 0x2231, 0xD0AF, 0x29E0,
    0x836F, 0x7A20, 0x88BE, 0x71F1, 0x94CD, 0x6D82, 0x9F1C, 0x6653,
    0xAC2B, 0x5564, 0xA7FA, 0x5EB5, 0xBB89, 0x42C6, 0xB058, 0x4917,
    0xDDE7, 0x24A8, 0xD636, 0x2F79, 0xCA45, 0x330A, 0xC194, 0x38DB,
    0xF2A3, 0x0BEC, 0xF972, 0x003D, 0xE501, 0x1C4E, 0xEED0, 0x179F,
    0x3E7F, 0xC730, 0x35AE, 0xCCE1, 0x29DD, 0xD092, 0x220C, 0xDB43,
    0x113B, 0xE874, 0x1AEA, 0xE3A5, 0x0699, 0xFFD6, 0x0D48, 0xF407,
    0x60F7, 0x99B8, 0x6B26, 0x9269, 0x7755, 0x8E1A, 0x7C84, 0x85CB,
    0x4FB3, 0xB6FC, 0x4462, 0xBD2D, 0x5811, 0xA15E, 0x53C0, 0xAA8F,
    0xFF91, 0x06DE, 0xF440, 0x0D0F, 0xE833, 0x117C, 0xE3E2, 0x1AAD,
    0xD0D5, 0x299A, 0xDB04, 0x224B, 0xC777, 0x3E38, 0xCCA6, 0x35E9,
    0xA119, 0x5856, 0xAAC8, 0x5387, 0xB6BB, 0x4FF4, 0xBD6A, 0x4425,
    0x8E5D, 0x7712, 0x858C, 0x7CC3, 0x99FF, 0x60B0, 0x922E, 0x6B61,
    0x4281, 0xBBCE, 0x4950, 0xB01F, 0x5523, 0xAC6C, 0x5EF2, 0xA7BD,
    0x6DC5, 0x948A, 0x6614, 0x9F5B, 0x7A67, 0x8328, 0x71B6, 0x88F9,
    0x1C09, 0xE546, 0x17D8, 0xEE97, 0x0BAB, 0xF2E4, 0x007A, 0xF935,
    0x334D, 0xCA02, 0x389C, 0xC1D3, 0x24EF, 0xDDA0, 0x2F3E, 0xD671,
    0x7CFE, 0x85B1, 0x772F, 0x8E60, 0x6B5C, 0x9213, 0x608D, 0x99C2,
    0x53BA, 0xAAF5, 0x586B, 0xA124, 0x4418, 0xBD57, 0x4FC9, 0xB686,
    0x2276, 0xDB39, 0x29A7, 0xD0E8, 0x35D4, 0xCC9B, 0x3E05, 0xC74A,
    0x0D32, 0xF47D, 0x06E3, 0xFFAC, 0x1A90, 0xE3DF, 0x1141, 0xE80E,
    0xC1EE, 0x38A1, 0xCA3F, 0x3370, 0xD64C, 0x2F03, 0xDD9D, 0x24D2,
    0xEEAA, 0x17E5, 0xE57B, 0x1C34, 0xF908, 0x0047, 0xF2D9, 0x0B96,
    0x9F66, 0x6629, 0x94B7, 0x6DF8, 0x88C4, 0x718B, 0x8315, 0x7A5A,
    0xB022, 0x496D, 0xBBF3, 0x42BC, 0xA780, 0x5ECF, 0xAC51, 0x551E,
];

// CRC-32 lookup table (polynomial 0xFA567D89)
const CRC32_TABLE: [u32; 256] = [
    0x00000000, 0xFA567D89, 0x0EFA869B, 0xF4ACFB12, 0x1DF50D36, 0xE7A370BF, 0x130F8BAD, 0xE959F624,
    0x3BEA1A6C, 0xC1BC67E5, 0x35109CF7, 0xCF46E17E, 0x261F175A, 0xDC496AD3, 0x28E591C1, 0xD2B3EC48,
    0x77D434D8, 0x8D824951, 0x792EB243, 0x8378CFCA, 0x6A2139EE, 0x90774467, 0x64DBBF75, 0x9E8DC2FC,
    0x4C3E2EB4, 0xB668533D, 0x42C4A82F, 0xB892D5A6, 0x51CB2382, 0xAB9D5E0B, 0x5F31A519, 0xA567D890,
    0xEFA869B0, 0x15FE1439, 0xE152EF2B, 0x1B0492A2, 0xF25D6486, 0x080B190F, 0xFCA7E21D, 0x06F19F94,
    0xD44273DC, 0x2E140E55, 0xDAB8F547, 0x20EE88CE, 0xC9B77EEA, 0x33E10363, 0xC74DF871, 0x3D1B85F8,
    0x987C5D68, 0x622A20E1, 0x9686DBF3, 0x6CD0A67A, 0x8589505E, 0x7FDF2DD7, 0x8B73D6C5, 0x7125AB4C,
    0xA3964704, 0x59C03A8D, 0xAD6CC19F, 0x573ABC16, 0xBE634A32, 0x443537BB, 0xB099CCA9, 0x4ACFB120,
    0x2506AEE9, 0xDF50D360, 0x2BFC2872, 0xD1AA55FB, 0x38F3A3DF, 0xC2A5DE56, 0x36092544, 0xCC5F58CD,
    0x1EECB485, 0xE4BAC90C, 0x1016321E, 0xEA404F97, 0x0319B9B3, 0xF94FC43A, 0x0DE33F28, 0xF7B542A1,
    0x52D29A31, 0xA884E7B8, 0x5C281CAA, 0xA67E6123, 0x4F279707, 0xB571EA8E, 0x41DD119C, 0xBB8B6C15,
    0x6938805D, 0x936EFDD4, 0x67C206C6, 0x9D947B4F, 0x74CD8D6B, 0x8E9BF0E2, 0x7A370BF0, 0x80617679,
    0xCAAEC759, 0x30F8BAD0, 0xC45441C2, 0x3E023C4B, 0xD75BCA6F, 0x2D0DB7E6, 0xD9A14CF4, 0x23F7317D,
    0xF144DD35, 0x0B12A0BC, 0xFFBE5BAE, 0x05E82627, 0xECB1D003, 0x16E7AD8A, 0xE24B5698, 0x181D2B11,
    0xBD7AF381, 0x472C8E08, 0xB380751A, 0x49D60893, 0xA08FFEB7, 0x5AD9833E, 0xAE75782C, 0x542305A5,
    0x8690E9ED, 0x7CC69464, 0x886A6F76, 0x723C12FF, 0x9B65E4DB, 0x61339952, 0x959F6240, 0x6FC91FC9,
    0x4A0D5DD2, 0xB05B205B, 0x44F7DB49, 0xBEA1A6C0, 0x57F850E4, 0xADAE2D6D, 0x5902D67F, 0xA354ABF6,
    0x71E747BE, 0x8BB13A37, 0x7F1DC125, 0x854BBCAC, 0x6C124A88, 0x96443701, 0x62E8CC13, 0x98BEB19A,
    0x3DD9690A, 0xC78F1483, 0x3323EF91, 0xC9759218, 0x202C643C, 0xDA7A19B5, 0x2ED6E2A7, 0xD4809F2E,
    0x06337366, 0xFC650EEF, 0x08C9F5FD, 0xF29F8874, 0x1BC67E50, 0xE19003D9, 0x153CF8CB, 0xEF6A8542,
    0xA5A53462, 0x5FF349EB, 0xAB5FB2F9, 0x5109CF70, 0xB8503954, 0x420644DD, 0xB6AABFCF, 0x4CFCC246,
    0x9E4F2E0E, 0x64195387, 0x90B5A895, 0x6AE3D51C, 0x83BA2338, 0x79EC5EB1, 0x8D40A5A3, 0x7716D82A,
    0xD27100BA, 0x28277D33, 0xDC8B8621, 0x26DDFBA8, 0xCF840D8C, 0x35D27005, 0xC17E8B17, 0x3B28F69E,
    0xE99B1AD6, 0x13CD675F, 0xE7619C4D, 0x1D37E1C4, 0xF46E17E0, 0x0E386A69, 0xFA94917B, 0x00C2ECF2,
    0x6F0BF33B, 0x955D8EB2, 0x61F175A0, 0x9BA70829, 0x72FEFE0D, 0x88A88384, 0x7C047896, 0x8652051F,
    0x54E1E957, 0xAEB794DE, 0x5A1B6FCC, 0xA04D1245, 0x4914E461, 0xB34299E8, 0x47EE62FA, 0xBDB81F73,
    0x18DFC7E3, 0xE289BA6A, 0x16254178, 0xEC733CF1, 0x052ACAD5, 0xFF7CB75C, 0x0BD04C4E, 0xF18631C7,
    0x2335DD8F, 0xD963A006, 0x2DCF5B14, 0xD799269D, 0x3EC0D0B9, 0xC496AD30, 0x303A5622, 0xCA6C2BAB,
    0x80A39A8B, 0x7AF5E702, 0x8E591C10, 0x740F6199, 0x9D5697BD, 0x6700EA34, 0x93AC1126, 0x69FA6CAF,
    0xBB4980E7, 0x411FFD6E, 0xB5B3067C, 0x4FE57BF5, 0xA6BC8DD1, 0x5CEAF058, 0xA8460B4A, 0x521076C3,
    0xF777AE53, 0x0D21D3DA, 0xF98D28C8, 0x03DB5541, 0xEA82A365, 0x10D4DEEC, 0xE47825FE, 0x1E2E5877,
    0xCC9DB43F, 0x36CBC9B6, 0xC26732A4, 0x38314F2D, 0xD168B909, 0x2B3EC480, 0xDF923F92, 0x25C4421B,
];

#[inline]
fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        let idx = ((crc >> 8) as u8 ^ b) as usize;
        crc = (crc << 8) ^ CRC16_TABLE[idx];
    }
    crc
}

#[inline]
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        let idx = ((crc >> 24) as u8 ^ b) as usize;
        crc = (crc << 8) ^ CRC32_TABLE[idx];
    }
    crc
}

enum RecvOutcome {
    Ack,
    Busy,
    Payload(Vec<u8>),
}

struct ParsedPacket {
    seq: u8,
    chan: u8,
    flags: u8,
    opcode: u8,
    payload: Vec<u8>,
}

/// OpenMV Protocol V2 client (for OpenMV firmware v5.0+).
pub struct ProtocolV2Client {
    port: Box<dyn SerialPort>,
    rx_buf: Vec<u8>,
    seq: u8,
    max_payload: usize,
    channels_by_name: HashMap<String, u8>,
    channels_dirty: bool,
    pub firmware_version: String,
}

impl ProtocolV2Client {
    /// Attempt to handshake OpenMV Protocol V2 over an already-opened serial port.
    /// Returns `Ok(Self)` if the board responds to `PROTO_SYNC`, or `Err((port, err))`
    /// returning the port so the caller can fall back to legacy USBDBG v1.
    pub fn try_handshake(mut port: Box<dyn SerialPort>) -> Result<Self, (Box<dyn SerialPort>, UsbDbgError)> {
        let _ = port.set_timeout(Duration::from_millis(50));
        let _ = port.clear(ClearBuffer::All);

        let mut client = Self {
            port,
            rx_buf: Vec::with_capacity(65536),
            seq: 0,
            max_payload: MIN_PAYLOAD_SIZE,
            channels_by_name: HashMap::new(),
            channels_dirty: false,
            firmware_version: "5.x".to_owned(),
        };

        if let Err(e) = client.resync_and_init(Duration::from_millis(350)) {
            return Err((client.port, e));
        }
        Ok(client)
    }

    fn resync_and_init(&mut self, sync_timeout: Duration) -> Result<(), UsbDbgError> {
        self.rx_buf.clear();
        self.max_payload = MIN_PAYLOAD_SIZE;

        // 1. PROTO_SYNC (up to 2 attempts)
        let mut synced = false;
        let mut last_err = UsbDbgError::Timeout;
        for _ in 0..2 {
            self.seq = 0;
            self.send_packet(OP_PROTO_SYNC, 0, 0, &[], Some(0))?;
            match self.recv_packet(sync_timeout) {
                Ok(RecvOutcome::Ack) | Ok(RecvOutcome::Payload(_)) => {
                    self.seq = 0;
                    synced = true;
                    break;
                }
                Ok(RecvOutcome::Busy) => {
                    self.seq = 0;
                    synced = true;
                    break;
                }
                Err(e) => {
                    last_err = e;
                    self.rx_buf.clear();
                }
            }
        }
        if !synced {
            return Err(last_err);
        }

        // 2. Negotiate capabilities (GET_CAPS / SET_CAPS)
        let caps_payload = match self.send_cmd_once(OP_PROTO_GET_CAPS, 0, &[])? {
            RecvOutcome::Payload(b) => b,
            _ => Vec::new(),
        };
        if caps_payload.len() >= 6 {
            let dev_max = u16::from_le_bytes([caps_payload[4], caps_payload[5]]) as usize;
            let negotiated = dev_max.min(PREFERRED_MAX_PAYLOAD).max(MIN_PAYLOAD_SIZE);
            self.max_payload = negotiated;

            let mut set_payload = [0u8; 16];
            // crc(1) | seq(2) | ack(4) | events(8) = 0x0F
            let flags: u32 = 0x0F;
            set_payload[0..4].copy_from_slice(&flags.to_le_bytes());
            set_payload[4..6].copy_from_slice(&(negotiated as u16).to_le_bytes());
            let _ = self.send_cmd_once(OP_PROTO_SET_CAPS, 0, &set_payload)?;
        }

        // 3. Query channel list
        self.refresh_channels_once()?;

        // 4. Query firmware version (best-effort)
        if let Ok(RecvOutcome::Payload(ver)) = self.send_cmd_once(OP_PROTO_VERSION, 0, &[]) {
            if ver.len() >= 9 {
                self.firmware_version = format!("{}.{}.{}", ver[6], ver[7], ver[8]);
            }
        }

        Ok(())
    }

    fn send_packet(
        &mut self,
        opcode: u8,
        channel: u8,
        flags: u8,
        data: &[u8],
        override_seq: Option<u8>,
    ) -> Result<(), UsbDbgError> {
        let seq = override_seq.unwrap_or(self.seq);
        let len = data.len();
        if len > self.max_payload {
            return Err(UsbDbgError::Protocol(format!(
                "Protocol V2 payload 过大: {len} > {}",
                self.max_payload
            )));
        }

        let total = HEADER_SIZE + len + if len > 0 { CRC32_SIZE } else { 0 };
        let mut pkt = Vec::with_capacity(total);
        pkt.extend_from_slice(&SYNC_WORD.to_le_bytes());
        pkt.push(seq);
        pkt.push(channel);
        pkt.push(flags);
        pkt.push(opcode);
        pkt.extend_from_slice(&(len as u16).to_le_bytes());
        let hcrc = crc16(&pkt[0..8]);
        pkt.extend_from_slice(&hcrc.to_le_bytes());

        if len > 0 {
            pkt.extend_from_slice(data);
            let dcrc = crc32(data);
            pkt.extend_from_slice(&dcrc.to_le_bytes());
        }

        self.port.write_all(&pkt)?;
        self.port.flush()?;
        Ok(())
    }

    fn try_parse_one(&mut self) -> Result<Option<ParsedPacket>, UsbDbgError> {
        loop {
            // Find SYNC_WORD (0xAA, 0xD5)
            let sync_pos = self
                .rx_buf
                .windows(2)
                .position(|w| w[0] == 0xAA && w[1] == 0xD5);
            match sync_pos {
                Some(pos) if pos > 0 => {
                    self.rx_buf.drain(0..pos);
                }
                None => {
                    if self.rx_buf.len() > 1 {
                        let keep = self.rx_buf.len() - 1;
                        self.rx_buf.drain(0..keep);
                    }
                    return Ok(None);
                }
                Some(0) => {}
                Some(_) => unreachable!(),
            }

            if self.rx_buf.len() < HEADER_SIZE {
                return Ok(None);
            }

            let seq = self.rx_buf[2];
            let chan = self.rx_buf[3];
            let flags = self.rx_buf[4];
            let opcode = self.rx_buf[5];
            let length = u16::from_le_bytes([self.rx_buf[6], self.rx_buf[7]]) as usize;
            let hcrc = u16::from_le_bytes([self.rx_buf[8], self.rx_buf[9]]);

            if length > self.max_payload || hcrc != crc16(&self.rx_buf[0..8]) {
                self.rx_buf.drain(0..1);
                continue;
            }

            let total = HEADER_SIZE + length + if length > 0 { CRC32_SIZE } else { 0 };
            if self.rx_buf.len() < total {
                return Ok(None);
            }

            let payload = if length > 0 {
                let data_slice = &self.rx_buf[HEADER_SIZE..HEADER_SIZE + length];
                let dcrc = u32::from_le_bytes([
                    self.rx_buf[HEADER_SIZE + length],
                    self.rx_buf[HEADER_SIZE + length + 1],
                    self.rx_buf[HEADER_SIZE + length + 2],
                    self.rx_buf[HEADER_SIZE + length + 3],
                ]);
                if dcrc != crc32(data_slice) {
                    self.rx_buf.drain(0..1);
                    continue;
                }
                data_slice.to_vec()
            } else {
                Vec::new()
            };

            self.rx_buf.drain(0..total);

            let seq_ok = (flags & FLAG_EVENT) != 0
                || (flags & FLAG_RTX) != 0
                || seq == self.seq
                || opcode == OP_PROTO_SYNC;
            if !seq_ok {
                return Err(UsbDbgError::Protocol(format!(
                    "序列号不匹配: expected {}, got {seq}",
                    self.seq
                )));
            }

            return Ok(Some(ParsedPacket {
                seq,
                chan,
                flags,
                opcode,
                payload,
            }));
        }
    }

    fn recv_packet(&mut self, timeout: Duration) -> Result<RecvOutcome, UsbDbgError> {
        let mut fragments = Vec::new();
        let mut deadline = Instant::now() + timeout;
        let mut tmp = [0u8; 4096];

        loop {
            // Try parsing already-buffered data first
            if let Some(pkt) = self.try_parse_one()? {
                // Duplicate retransmission handling
                if (pkt.flags & FLAG_RTX) != 0 && pkt.seq != self.seq {
                    if (pkt.flags & FLAG_ACK_REQ) != 0 {
                        self.send_packet(pkt.opcode, pkt.chan, FLAG_ACK, &[], Some(pkt.seq))?;
                    }
                    continue;
                }

                // Acknowledge if requested
                if (pkt.flags & FLAG_ACK_REQ) != 0 {
                    self.send_packet(pkt.opcode, pkt.chan, FLAG_ACK, &[], Some(pkt.seq))?;
                }

                // Handle asynchronous event packets
                if (pkt.flags & FLAG_EVENT) != 0 {
                    if pkt.chan == 0 && pkt.payload.len() >= 2 {
                        let ev = u16::from_le_bytes([pkt.payload[0], pkt.payload[1]]);
                        if ev == EVENT_CHANNEL_REGISTERED {
                            self.channels_dirty = true;
                        } else if ev == EVENT_SOFT_REBOOT {
                            // Firmware soft-reboot resets device sequence counter to 0
                            self.channels_dirty = true;
                            return Err(UsbDbgError::Protocol("设备触发软重启，需要重同步".to_owned()));
                        }
                    }
                    continue;
                }

                // Advance sequence counter
                self.seq = self.seq.wrapping_add(1);

                // Fragmented payload
                if (pkt.flags & FLAG_FRAGMENT) != 0 {
                    fragments.extend_from_slice(&pkt.payload);
                    deadline = Instant::now() + timeout;
                    continue;
                }

                // NAK handling
                if (pkt.flags & FLAG_NAK) != 0 {
                    let status = if pkt.payload.len() >= 2 {
                        u16::from_le_bytes([pkt.payload[0], pkt.payload[1]])
                    } else {
                        0xFFFF
                    };
                    return match status {
                        STATUS_BUSY => Ok(RecvOutcome::Busy),
                        STATUS_TIMEOUT => Err(UsbDbgError::Timeout),
                        STATUS_CHECKSUM => Err(UsbDbgError::Protocol("设备返回 CHECKSUM NAK".to_owned())),
                        STATUS_SEQUENCE => Err(UsbDbgError::Protocol("设备返回 SEQUENCE NAK".to_owned())),
                        other => Err(UsbDbgError::Protocol(format!(
                            "设备返回 NAK (status=0x{other:04X})"
                        ))),
                    };
                }

                if !fragments.is_empty() {
                    fragments.extend_from_slice(&pkt.payload);
                    return Ok(RecvOutcome::Payload(fragments));
                }

                if pkt.payload.is_empty() {
                    return Ok(RecvOutcome::Ack);
                } else {
                    return Ok(RecvOutcome::Payload(pkt.payload));
                }
            }

            if Instant::now() >= deadline {
                return Err(UsbDbgError::Timeout);
            }

            match self.port.read(&mut tmp) {
                Ok(0) => {
                    return Err(UsbDbgError::Io(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "serial port EOF",
                    )));
                }
                Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::Interrupted => {
                    continue;
                }
                Err(e) => return Err(UsbDbgError::Io(e)),
            }
        }
    }

    fn send_cmd_once(
        &mut self,
        opcode: u8,
        channel: u8,
        data: &[u8],
    ) -> Result<RecvOutcome, UsbDbgError> {
        self.send_packet(opcode, channel, 0, data, None)?;
        self.recv_packet(PACKET_TIMEOUT)
    }

    /// Sends a command and automatically resyncs + retries once on NAK/sequence/checksum/timeout
    /// (self-healing against hot-plug glitches and high-frequency protocol hiccups).
    fn send_cmd(&mut self, opcode: u8, channel: u8, data: &[u8]) -> Result<RecvOutcome, UsbDbgError> {
        match self.send_cmd_once(opcode, channel, data) {
            Ok(outcome) => Ok(outcome),
            Err(UsbDbgError::Protocol(_)) | Err(UsbDbgError::Timeout) => {
                self.resync_and_init(Duration::from_millis(500))?;
                self.send_cmd_once(opcode, channel, data)
            }
            Err(e) => Err(e),
        }
    }

    fn send_cmd_bytes(
        &mut self,
        opcode: u8,
        channel: u8,
        data: &[u8],
    ) -> Result<Vec<u8>, UsbDbgError> {
        match self.send_cmd(opcode, channel, data)? {
            RecvOutcome::Payload(bytes) => Ok(bytes),
            RecvOutcome::Ack => Ok(Vec::new()),
            RecvOutcome::Busy => Ok(Vec::new()),
        }
    }

    fn refresh_channels_once(&mut self) -> Result<(), UsbDbgError> {
        self.channels_dirty = false;
        let payload = match self.send_cmd_once(OP_CHANNEL_LIST, 0, &[])? {
            RecvOutcome::Payload(b) => b,
            _ => Vec::new(),
        };
        self.channels_by_name.clear();
        for entry in payload.chunks_exact(16) {
            let cid = entry[0];
            let raw_name = &entry[2..16];
            let nul = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len());
            let name = String::from_utf8_lossy(&raw_name[..nul]).into_owned();
            if !name.is_empty() {
                self.channels_by_name.insert(name, cid);
            }
        }
        Ok(())
    }

    fn refresh_channels(&mut self) -> Result<(), UsbDbgError> {
        self.channels_dirty = false;
        let payload = self.send_cmd_bytes(OP_CHANNEL_LIST, 0, &[])?;
        self.channels_by_name.clear();
        for entry in payload.chunks_exact(16) {
            let cid = entry[0];
            let raw_name = &entry[2..16];
            let nul = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len());
            let name = String::from_utf8_lossy(&raw_name[..nul]).into_owned();
            if !name.is_empty() {
                self.channels_by_name.insert(name, cid);
            }
        }
        Ok(())
    }

    fn channel_id(&mut self, name: &str) -> Result<u8, UsbDbgError> {
        if self.channels_dirty {
            self.refresh_channels()?;
        }
        self.channels_by_name
            .get(name)
            .copied()
            .ok_or_else(|| UsbDbgError::Protocol(format!("未找到协议通道: {name}")))
    }

    fn channel_ioctl(&mut self, cid: u8, cmd: u32, args: &[u32]) -> Result<(), UsbDbgError> {
        let mut payload = Vec::with_capacity(4 + args.len() * 4);
        payload.extend_from_slice(&cmd.to_le_bytes());
        for a in args {
            payload.extend_from_slice(&a.to_le_bytes());
        }
        let _ = self.send_cmd(OP_CHANNEL_IOCTL, cid, &payload)?;
        Ok(())
    }

    fn channel_size(&mut self, cid: u8) -> Result<u32, UsbDbgError> {
        let payload = self.send_cmd_bytes(OP_CHANNEL_SIZE, cid, &[])?;
        if payload.len() < 4 {
            return Ok(0);
        }
        Ok(u32::from_le_bytes([
            payload[0], payload[1], payload[2], payload[3],
        ]))
    }

    fn channel_read(&mut self, cid: u8, offset: u32, length: u32) -> Result<Vec<u8>, UsbDbgError> {
        let mut req = [0u8; 8];
        req[0..4].copy_from_slice(&offset.to_le_bytes());
        req[4..8].copy_from_slice(&length.to_le_bytes());
        self.send_cmd_bytes(OP_CHANNEL_READ, cid, &req)
    }

    fn channel_write(&mut self, cid: u8, data: &[u8]) -> Result<(), UsbDbgError> {
        let chunk_size = self.max_payload.saturating_sub(8).max(16);
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + chunk_size).min(data.len());
            let chunk = &data[offset..end];
            let mut payload = Vec::with_capacity(8 + chunk.len());
            payload.extend_from_slice(&(offset as u32).to_le_bytes());
            payload.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            payload.extend_from_slice(chunk);
            let _ = self.send_cmd(OP_CHANNEL_WRITE, cid, &payload)?;
            offset = end;
        }
        Ok(())
    }

    fn poll_channel_bit(&mut self, cid: u8) -> Result<bool, UsbDbgError> {
        let payload = self.send_cmd_bytes(OP_CHANNEL_POLL, 0, &[])?;
        if payload.len() < 4 {
            return Ok(false);
        }
        let bits = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        Ok((bits & (1u32 << (cid as u32))) != 0)
    }

    // --- Public high-level methods matching worker interface ---

    pub fn sys_reset(&mut self) -> Result<(), UsbDbgError> {
        // SYS_RESET immediately reboots the board and never sends a response
        self.send_packet(OP_SYS_RESET, 0, 0, &[], None)
    }

    pub fn sys_boot(&mut self) -> Result<(), UsbDbgError> {
        // SYS_BOOT immediately jumps into OpenMV DFU bootloader without physical jumper
        self.send_packet(OP_SYS_BOOT, 0, 0, &[], None)
    }

    pub fn fb_enable(&mut self, enable: bool) -> Result<(), UsbDbgError> {
        let stream_id = self.channel_id("stream")?;
        self.channel_ioctl(stream_id, IOCTL_STREAM_RAW_CTRL, &[0])?;
        self.channel_ioctl(stream_id, IOCTL_STREAM_CTRL, &[if enable { 1 } else { 0 }])?;
        Ok(())
    }

    pub fn script_stop(&mut self) -> Result<(), UsbDbgError> {
        let stdin_id = self.channel_id("stdin")?;
        self.channel_ioctl(stdin_id, IOCTL_STDIN_STOP, &[])?;
        let deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < deadline {
            if !self.poll_channel_bit(stdin_id)? {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    }

    pub fn script_exec(&mut self, script: &str) -> Result<(), UsbDbgError> {
        let stdin_id = self.channel_id("stdin")?;
        if self.poll_channel_bit(stdin_id)? {
            self.script_stop()?;
        }
        self.channel_ioctl(stdin_id, IOCTL_STDIN_RESET, &[])?;
        self.channel_write(stdin_id, script.as_bytes())?;
        self.channel_ioctl(stdin_id, IOCTL_STDIN_EXEC, &[])?;
        Ok(())
    }

    pub fn poll_logs(&mut self) -> Result<String, UsbDbgError> {
        let stdout_id = self.channel_id("stdout")?;
        let size = self.channel_size(stdout_id)?;
        if size == 0 {
            return Ok(String::new());
        }
        let read_len = size.min(64 * 1024);
        let data = self.channel_read(stdout_id, 0, read_len)?;
        Ok(String::from_utf8_lossy(&data).into_owned())
    }

    pub fn poll_frame(&mut self, seq: u64) -> Result<Option<FrameData>, UsbDbgError> {
        let stream_id = self.channel_id("stream")?;

        // Lock stream buffer; BUSY simply means no new frame is ready yet
        match self.send_cmd(OP_CHANNEL_LOCK, stream_id, &[])? {
            RecvOutcome::Busy => return Ok(None),
            RecvOutcome::Ack | RecvOutcome::Payload(_) => {}
        }

        let res = (|| -> Result<Option<FrameData>, UsbDbgError> {
            let size = self.channel_size(stream_id)?;
            if size <= 20 || size as usize > 16 * 1024 * 1024 {
                return Ok(None);
            }

            let data = self.channel_read(stream_id, 0, size)?;
            if data.len() < 20 {
                return Ok(None);
            }

            let width = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            let height = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
            let pixformat = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
            let offset = u32::from_le_bytes([data[16], data[17], data[18], data[19]]) as usize;

            if width == 0 || height == 0 || offset >= data.len() {
                return Ok(None);
            }

            let raw = &data[offset..];
            match pixformat {
                PIXFORMAT_JPEG => match image::load_from_memory_with_format(raw, ImageFormat::Jpeg) {
                    Ok(img) => {
                        let rgb_img = img.to_rgb8();
                        let (dw, dh) = rgb_img.dimensions();
                        Ok(Some(FrameData {
                            width: dw,
                            height: dh,
                            rgb: rgb_img.into_raw(),
                            jpeg: Some(raw.to_vec()),
                            seq,
                            ts_ms: now_ts_ms(),
                            log_cursor: 0,
                        }))
                    }
                    Err(_) => Ok(None),
                },
                PIXFORMAT_GRAYSCALE => {
                    let expected = (width as usize).saturating_mul(height as usize);
                    if raw.len() < expected {
                        return Ok(None);
                    }
                    let mut rgb = Vec::with_capacity(expected * 3);
                    for &g in &raw[..expected] {
                        rgb.push(g);
                        rgb.push(g);
                        rgb.push(g);
                    }
                    Ok(Some(FrameData {
                        width,
                        height,
                        rgb,
                        jpeg: None,
                        seq,
                        ts_ms: now_ts_ms(),
                        log_cursor: 0,
                    }))
                }
                PIXFORMAT_RGB565 => {
                    let expected = (width as usize).saturating_mul(height as usize) * 2;
                    if raw.len() < expected {
                        return Ok(None);
                    }
                    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
                    for chunk in raw[..expected].chunks_exact(2) {
                        let pixel = u16::from_le_bytes([chunk[0], chunk[1]]);
                        let r5 = ((pixel >> 11) & 0x1F) as u8;
                        let g6 = ((pixel >> 5) & 0x3F) as u8;
                        let b5 = (pixel & 0x1F) as u8;
                        rgb.push((r5 << 3) | (r5 >> 2));
                        rgb.push((g6 << 2) | (g6 >> 4));
                        rgb.push((b5 << 3) | (b5 >> 2));
                    }
                    Ok(Some(FrameData {
                        width,
                        height,
                        rgb,
                        jpeg: None,
                        seq,
                        ts_ms: now_ts_ms(),
                        log_cursor: 0,
                    }))
                }
                _ => Ok(None),
            }
        })();

        // Always unlock stream channel
        let _ = self.send_cmd(OP_CHANNEL_UNLOCK, stream_id, &[]);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_v2_crc() {
        // SYNC=0xD5AA, seq=0, chan=0, flags=0, op=0, len=0
        let hdr = [0xAA, 0xD5, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let c16 = crc16(&hdr);
        assert_ne!(c16, 0);
        let c32 = crc32(b"openmv");
        assert_ne!(c32, 0);
    }
}

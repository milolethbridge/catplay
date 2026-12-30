use std::io;
use std::mem;
use std::os::unix::io::RawFd;
use std::time::{Duration, Instant};

use macaddr::MacAddr6;

use crate::{AF_BLUETOOTH, BTPROTO_HCI, HCI_CHANNEL_CONTROL, MGMT_INDEX_NONE, MgmtEv, MgmtOp, MgmtStatus, SockAddrHci};

const MGMT_TIMEOUT: Duration = Duration::from_secs(2);
const HCI_RSSI_INVALID: i8 = 127;

pub fn parse_hci_index(adapter: &str) -> u16 {
    adapter
        .strip_prefix("hci")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0)
}

fn send_mgmt_packet_with_reply(fd: RawFd, opcode: u16, index: u16, payload: &[u8]) -> io::Result<(MgmtStatus, Vec<u8>)> {
    let mut packet = Vec::with_capacity(6 + payload.len());
    packet.extend_from_slice(&opcode.to_le_bytes());
    packet.extend_from_slice(&index.to_le_bytes());
    packet.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    packet.extend_from_slice(payload);

    let mut written_total = 0;
    while written_total < packet.len() {
        let written = unsafe {
            libc::write(
                fd,
                packet[written_total..].as_ptr() as *const _,
                packet.len() - written_total,
            )
        };
        if written < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "mgmt socket write returned 0"));
        }
        written_total += written as usize;
    }

    let deadline = Instant::now() + MGMT_TIMEOUT;
    let mut buf = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "mgmt response timed out"));
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if ready == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "mgmt response timed out"));
        }

        let len = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if len < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt socket closed"));
        }

        if len < 6 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt header too short"));
        }

        let evt_opcode = u16::from_le_bytes([buf[0], buf[1]]);
        let _evt_index = u16::from_le_bytes([buf[2], buf[3]]);
        let evt_len = u16::from_le_bytes([buf[4], buf[5]]) as usize;
        if (len as usize) < 6 + evt_len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt payload too short"));
        }

        match MgmtEv::from(evt_opcode) {
            MgmtEv::CmdComplete => {
                if evt_len < 3 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt cmd complete too short"));
                }

                let rsp_opcode = u16::from_le_bytes([buf[6], buf[7]]);
                let status = MgmtStatus::from(buf[8]);
                if rsp_opcode != opcode {
                    continue;
                }
                let body = buf[9..6 + evt_len].to_vec();
                return Ok((status, body));
            }

            MgmtEv::CmdStatus => {
                if evt_len < 3 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "mgmt cmd status too short"));
                }

                let rsp_opcode = u16::from_le_bytes([buf[6], buf[7]]);
                let status = MgmtStatus::from(buf[8]);
                if rsp_opcode != opcode {
                    continue;
                }
                if status == MgmtStatus::Success {
                    continue;
                }
                return Ok((status, Vec::new()));
            }
            _ => continue,
        }
    }
}

fn send_mgmt_packet(fd: RawFd, opcode: u16, index: u16, payload: &[u8]) -> io::Result<()> {
    let (status, _) = send_mgmt_packet_with_reply(fd, opcode, index, payload)?;
    if status != MgmtStatus::Success {
        return Err(io::Error::other(format!("MGMT failed (status={status})")));
    }
    Ok(())
}

pub fn uuid_string_to_mgmt_le_bytes(uuid: &str) -> Result<[u8; 16], String> {
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return Err("UUID must be 32 hex digits".into());
    }

    let mut bytes = [0u8; 16];
    for i in 0..16 {
        bytes[i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())?;
    }

    bytes.reverse(); // little endian
    Ok(bytes)
}

/// Allows overriding EIR UUIDs and device class at runtime which otherwise - with modern BlueZ - lives in bluetoothd.conf.
pub struct HciSocket {
    fd: RawFd,
    adapter: u16,
}

impl HciSocket {
    /// `adapter` - for hci1, the value is `1`
    pub fn new(adapter: u16) -> io::Result<Self> {
        let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW, BTPROTO_HCI) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let addr = SockAddrHci {
            family: AF_BLUETOOTH as u16,
            dev: MGMT_INDEX_NONE,
            channel: HCI_CHANNEL_CONTROL,
        };

        let ret = unsafe {
            libc::bind(
                fd,
                &addr as *const SockAddrHci as *const libc::sockaddr,
                mem::size_of::<SockAddrHci>() as u32,
            )
        };

        if ret != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        Ok(Self { fd, adapter })
    }

    /// Set HCI class 0x200408 = [0x20, 0x04, 0x00(forced by kernel)]
    pub fn set_class(&self, mut class: [u8; 2]) -> io::Result<()> {
        class.reverse(); // little endian
        send_mgmt_packet(self.fd, MgmtOp::SetDevClass as u16, self.adapter, &class)
    }

    /// Add EIR advertisement UUID
    pub fn add_uuid(&self, uuid: &str) -> io::Result<()> {
        let uuid_le = uuid_string_to_mgmt_le_bytes(uuid).map_err(|e| io::Error::other(format!("invalid uuid: {}", e)))?;
        let mut payload = uuid_le.to_vec();
        payload.push(0x00); // null terminator
        send_mgmt_packet(self.fd, MgmtOp::AddUuid as u16, self.adapter, &payload)
    }

    /// Queries the live BR/EDR connection RSSI (in dBm) via `MGMT_OP_GET_CONN_INFO`.
    /// Returns `Ok(None)` if the peer is not connected or RSSI is unavailable (`127`).
    pub fn get_conn_rssi(&self, mac: MacAddr6) -> io::Result<Option<i8>> {
        let bytes = mac.as_bytes();
        // mgmt_cp_get_conn_info: bdaddr[6] (LE) + type (0 = BDADDR_BREDR)
        let payload = [bytes[5], bytes[4], bytes[3], bytes[2], bytes[1], bytes[0], 0x00];
        let (status, body) = send_mgmt_packet_with_reply(self.fd, MgmtOp::GetConnInfo as u16, self.adapter, &payload)?;
        if status == MgmtStatus::NotConnected {
            return Ok(None);
        }
        if status != MgmtStatus::Success {
            return Err(io::Error::other(format!("MGMT GetConnInfo failed (status={status})")));
        }
        // mgmt_rp_get_conn_info: bdaddr[6] + type(1) + rssi(1) + tx_power(1) + max_tx_power(1)
        if body.len() < 10 {
            return Ok(None);
        }
        let rssi = body[7] as i8;
        if rssi == HCI_RSSI_INVALID {
            Ok(None)
        } else {
            Ok(Some(rssi))
        }
    }
}

impl Drop for HciSocket {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

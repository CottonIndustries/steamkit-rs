//! The payload of one cached server list entry.
//!
//! The repeated field 1 envelope that wraps a whole list lives in
//! [`super::basic_server_list`]; each of its entries is one of these
//! length-prefixed protobuf messages, the same as SteamKit2 writes, so the
//! cache files are interchangeable:
//!
//! ```text
//! payload:= field1 address | field2 port | field3 protocols
//! field1 := 0x0A varint(len) utf8-bytes  // string
//! field2 := 0x10 varint(port)            // int32
//! field3 := 0x18 varint(protocols)       // enum
//! ```
//!
//! Fields holding their default value (empty address, port 0, protocols 0) are
//! left out.

use crate::error::SteamError;
use crate::networking::steam3::protocol_type::ProtocolTypes;

use super::server_record::{is_valid_host, tcp_udp_protocol_types, ServerRecord, MAX_HOST_LENGTH};

/// One cached server list entry.
#[derive(Clone, Debug, Default)]
pub struct BasicServerListProto {
    /// The address of the server (an IP address or a DNS host name).
    pub(crate) address: String,
    /// The port of the server.
    pub(crate) port: u16,
    /// The protocol types the server supports. If missing, `Tcp | Udp` is assumed.
    pub(crate) protocols: Option<ProtocolTypes>,
}

impl BasicServerListProto {
    /// Creates a payload for the given address, port and protocol types.
    pub fn new(address: String, port: u16, protocols: ProtocolTypes) -> Self {
        BasicServerListProto {
            address,
            port,
            protocols: Some(protocols),
        }
    }

    /// The address of the server.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The port of the server.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The protocol types the server supports; `Tcp | Udp` if the value was
    /// missing.
    pub fn protocols(&self) -> ProtocolTypes {
        self.protocols.unwrap_or_else(tcp_udp_protocol_types)
    }

    /// Creates a payload from a server record.
    pub fn from_server_record(record: &ServerRecord) -> Self {
        BasicServerListProto {
            address: record.get_host(),
            port: record.get_port(),
            protocols: Some(record.protocol_types()),
        }
    }

    /// Converts back to a server record, resolving a DNS address.
    ///
    /// The address and protocol mask come from an untrusted cache file, so
    /// both are validated before they can reach the connection code: the host
    /// before it can reach the WebSocket URI builder, and the mask against the
    /// transports this client actually understands.
    pub(crate) async fn to_server_record(&self) -> Result<ServerRecord, SteamError> {
        if !is_valid_host(&self.address) {
            return Err(SteamError::InvalidArgument(format!(
                "Server list entry has an invalid host: {:?}",
                self.address
            )));
        }

        let protocols = self.protocols();

        if protocols.raw() & !ProtocolTypes::ALL.raw() != 0 {
            return Err(SteamError::InvalidArgument(format!(
                "Server list entry has unsupported protocol bits: {:#x}",
                protocols.raw()
            )));
        }

        if protocols == ProtocolTypes::NONE {
            return Err(SteamError::InvalidArgument(
                "Server list entry has no protocol types set".to_string(),
            ));
        }

        Ok(ServerRecord::create_server(
            &self.address,
            self.port,
            protocols,
        ))
    }

    /// Encodes the entry as a protobuf message.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();

        if !self.address.is_empty() {
            write_tag(&mut out, 1, WireType::LengthDelimited);
            write_varint(&mut out, self.address.len() as u64);
            out.extend_from_slice(self.address.as_bytes());
        }

        if self.port != 0 {
            write_tag(&mut out, 2, WireType::Varint);
            write_varint(&mut out, u64::from(self.port));
        }

        if let Some(protocols) = self.protocols {
            if protocols.raw() != 0 {
                write_tag(&mut out, 3, WireType::Varint);
                write_varint(&mut out, u64::from(protocols.raw()));
            }
        }

        out
    }

    /// Decodes an entry from a protobuf message.
    pub fn decode(data: &[u8]) -> Result<Self, SteamError> {
        let mut result = BasicServerListProto::default();
        let mut cursor = Cursor::new(data);

        while !cursor.is_empty() {
            let tag = cursor.read_varint()?;
            let field = tag >> 3;
            let wire_type = WireType::from_tag(tag)?;

            match (field, wire_type) {
                (1, WireType::LengthDelimited) => {
                    let length = cursor.read_varint()?;
                    if length > MAX_HOST_LENGTH as u64 {
                        return Err(SteamError::Malformed(format!(
                            "Server address is too long: {length} bytes"
                        )));
                    }
                    let bytes = cursor.read_bytes(length as usize)?;
                    result.address = String::from_utf8(bytes.to_vec()).map_err(|error| {
                        SteamError::Malformed(format!("Invalid UTF-8 in server address: {error}"))
                    })?;
                }
                (2, WireType::Varint) => {
                    result.port = cursor.read_varint()? as u16;
                }
                (3, WireType::Varint) => {
                    result.protocols = Some(ProtocolTypes(cursor.read_varint()? as u32));
                }
                _ => cursor.skip(wire_type)?,
            }
        }

        Ok(result)
    }
}

/// The protobuf wire types used here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireType {
    Varint,
    Fixed64,
    LengthDelimited,
    StartGroup,
    EndGroup,
    Fixed32,
}

impl WireType {
    pub(crate) fn from_tag(tag: u64) -> Result<Self, SteamError> {
        match tag & 0x07 {
            0 => Ok(WireType::Varint),
            1 => Ok(WireType::Fixed64),
            2 => Ok(WireType::LengthDelimited),
            3 => Ok(WireType::StartGroup),
            4 => Ok(WireType::EndGroup),
            5 => Ok(WireType::Fixed32),
            other => Err(SteamError::Malformed(format!(
                "Unknown protobuf wire type {other}"
            ))),
        }
    }

    fn skip_size(self) -> Option<usize> {
        match self {
            WireType::Fixed64 => Some(8),
            WireType::Fixed32 => Some(4),
            _ => None,
        }
    }
}

/// Writes a protobuf tag byte.
pub(crate) fn write_tag(out: &mut Vec<u8>, field: u64, wire_type: WireType) {
    let wire = match wire_type {
        WireType::Varint => 0u64,
        WireType::Fixed64 => 1,
        WireType::LengthDelimited => 2,
        WireType::StartGroup => 3,
        WireType::EndGroup => 4,
        WireType::Fixed32 => 5,
    };

    write_varint(out, (field << 3) | wire);
}

/// Writes a base-128 varint.
pub(crate) fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

/// A minimal protobuf reader.
pub(crate) struct Cursor<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Cursor { data, position: 0 }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.position >= self.data.len()
    }

    pub(crate) fn read_varint(&mut self) -> Result<u64, SteamError> {
        let mut result: u64 = 0;
        let mut shift = 0;

        loop {
            if self.position >= self.data.len() {
                return Err(SteamError::Malformed(
                    "Unexpected end of protobuf data".to_string(),
                ));
            }

            let byte = self.data[self.position];
            self.position += 1;

            result |= u64::from(byte & 0x7F) << shift;

            if byte & 0x80 == 0 {
                break;
            }

            shift += 7;
            if shift > 63 {
                return Err(SteamError::Malformed(
                    "Protobuf varint is too long".to_string(),
                ));
            }
        }

        Ok(result)
    }

    pub(crate) fn read_bytes(&mut self, length: usize) -> Result<&'a [u8], SteamError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or_else(|| SteamError::Malformed("Protobuf length overflow".to_string()))?;

        if end > self.data.len() {
            return Err(SteamError::Malformed(
                "Unexpected end of protobuf data".to_string(),
            ));
        }

        let bytes = &self.data[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    pub(crate) fn skip(&mut self, wire_type: WireType) -> Result<(), SteamError> {
        match wire_type {
            WireType::Varint => {
                self.read_varint()?;
            }
            WireType::LengthDelimited => {
                let length = self.read_varint()? as usize;
                self.read_bytes(length)?;
            }
            other => {
                let size = other.skip_size().ok_or_else(|| {
                    SteamError::Malformed(format!(
                        "Unsupported protobuf wire type in server list: {other:?}"
                    ))
                })?;
                self.read_bytes(size)?;
            }
        }

        Ok(())
    }
}

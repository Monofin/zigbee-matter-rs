//! OTA wire dispatch. The session owner supplies the approved-image policy.
use crate::responses;
use anyhow::Result;
use zigbee_zcl::foundation::GeneralCommand;
use zigbee_zcl::{
    Direction, Frame, FrameType, PayloadError,
    cluster::{Command, Ota},
};

pub const CLUSTER: u16 = 0x0019;

pub enum Response {
    Ota(Ota),
    Default(u8),
}

pub fn reply(
    kind: u8,
    frame: Frame<'_>,
    respond: impl FnOnce(Ota) -> Result<Response>,
) -> Result<Option<Vec<u8>>> {
    let header = frame.header;
    if !matches!(kind, 0 | 1)
        || header.direction != Direction::ClientToServer
        || header.frame_type != FrameType::ClusterSpecific
        || header.manufacturer.is_some()
    {
        return Ok(None);
    }
    let decoded =
        if header.command_id == 3 && frame.payload.first().is_some_and(|bits| bits & !3 != 0) {
            // Later revisions may add trailing fields to an Image Block request.
            Command::decode_prefix(CLUSTER, frame).map(|(cmd, _)| cmd)
        } else {
            Command::decode(CLUSTER, frame)
        };
    let response = match decoded {
        Ok(Command::Ota(request)) => respond(request)?,
        Err(PayloadError::UnsupportedClusterCommand(_)) => Response::Default(0x81),
        _ => Response::Default(0x80),
    };
    Ok(match response {
        Response::Default(0) if header.disable_default_response => None,
        Response::Default(status) => Some(responses::reply(
            header,
            GeneralCommand::DefaultResponse,
            &[header.command_id, status],
        )),
        Response::Ota(command) => {
            let command = Command::Ota(command);
            let mut wire = Vec::new();
            Frame {
                header: zigbee_zcl::Header {
                    direction: Direction::ServerToClient,
                    command_id: command.key().command,
                    disable_default_response: true,
                    ..header
                },
                payload: &command.encode()?,
            }
            .encode_into(&mut wire);
            Some(wire)
        }
    })
}

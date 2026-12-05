//! ZCL R8 §2.5.12.2. Dispatch decides the status; delivery and the request
//! header decide whether that status belongs on the wire.
use zigbee_zcl::{Direction, Frame, FrameType, Header, foundation::GeneralCommand};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Success,
    Failure,
    Malformed,
    UnsupportedCommand,
    InsufficientSpace,
}

impl Outcome {
    pub(crate) fn default_reply(self, kind: u8, frame: Frame<'_>) -> Option<Vec<u8>> {
        if !matches!(kind, 0 | 1)
            || matches!(
                frame.header.general_command(),
                Some(GeneralCommand::DefaultResponse | GeneralCommand::WriteAttributesNoResponse)
            )
        {
            return None;
        }
        let status = match self {
            Self::Success if frame.header.disable_default_response => return None,
            Self::Success => 0,
            Self::Failure => 1,
            Self::Malformed => 0x80,
            Self::UnsupportedCommand => 0x81,
            Self::InsufficientSpace => 0x89,
        };
        Some(reply(
            frame.header,
            GeneralCommand::DefaultResponse,
            &[frame.header.command_id, status],
        ))
    }
}

pub(crate) fn reply(request: Header, command: GeneralCommand, payload: &[u8]) -> Vec<u8> {
    let direction = match request.direction {
        Direction::ClientToServer => Direction::ServerToClient,
        Direction::ServerToClient => Direction::ClientToServer,
    };
    let mut wire = Vec::new();
    Frame {
        header: Header {
            frame_type: FrameType::General,
            direction,
            command_id: command as u8,
            disable_default_response: true,
            ..request
        },
        payload,
    }
    .encode_into(&mut wire);
    wire
}

#![forbid(unsafe_code)]

pub mod pdf_merge;
pub mod pdf_tables;

pub mod sage {
    pub mod ipc {
        pub mod v2 {
            include!(concat!(env!("OUT_DIR"), "/sage.ipc.v2.rs"));
        }
    }
}

pub const PROTOCOL_VERSION: u32 = 2;
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

impl std::fmt::Debug for sage::ipc::v2::SaveModelConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SaveModelConnection { credentials: [REDACTED] }")
    }
}

impl Drop for sage::ipc::v2::SaveModelConnection {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.api_key.zeroize();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn model_credentials_are_redacted_from_enclosing_frame_debug_output() {
        use super::sage::ipc::v2 as wire;
        let secret = wire::SaveModelConnection {
            connection_id: "fixture".into(),
            expected_revision: 0,
            name: "Fixture".into(),
            model: "fixture-model".into(),
            base_url: "https://example.com".into(),
            api_key: "fixture-credential-never-for-logs".into(),
            select: true,
        };
        assert!(std::mem::needs_drop::<wire::SaveModelConnection>());
        let frame = wire::Frame {
            payload: Some(wire::frame::Payload::UiCommand(wire::UiCommand {
                request_id: "fixture-request".into(),
                command: Some(wire::ui_command::Command::ModelConfigurationCommand(
                    wire::ModelConfigurationCommand {
                        operation: Some(wire::model_configuration_command::Operation::Save(secret)),
                    },
                )),
            })),
            ..Default::default()
        };
        let debug = format!("{frame:?}");
        assert!(!debug.contains("fixture-credential-never-for-logs"));
        assert!(!debug.contains("https://example.com"));
        assert!(debug.contains("[REDACTED]"));
    }
}

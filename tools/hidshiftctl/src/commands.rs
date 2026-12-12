use std::error::Error;

use hidshift::management::ManagementCommand;

use crate::cli::{Arguments, CliCommand};
use crate::format::{
    print_destinations, print_devices, print_history, print_mirror_candidates, print_response,
    print_setting_description, print_settings,
};
use crate::json::run_json;
use crate::settings::setting_command;
use crate::transport::{ManagementTransport, ensure_ok, request};

pub(super) async fn run(arguments: Arguments) -> Result<(), Box<dyn Error>> {
    if arguments.json {
        return run_json(arguments).await;
    }
    let mut transport = ManagementTransport::new(arguments.transport);
    match arguments.command {
        CliCommand::Request(command) => {
            let response = request(&mut transport, command).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::Diagnostics => {
            let response = request(&mut transport, ManagementCommand::GetDiagnostics).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::History => print_history(&mut transport).await,
        CliCommand::MirrorList => print_mirror_candidates(&mut transport).await,
        CliCommand::SettingsList => print_settings(&mut transport).await,
        CliCommand::SettingDescribe { key } => {
            print_setting_description(&key)?;
            Ok(())
        }
        CliCommand::SettingGet {
            key,
            input,
            destination,
        } => {
            let command = setting_command(&key, input, destination.as_deref(), None)?;
            let response = request(&mut transport, command).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::SettingSet {
            key,
            input,
            destination,
            value,
        } => {
            let command = setting_command(&key, input, destination.as_deref(), Some(value))?;
            let response = request(&mut transport, command).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::Overview => {
            for command in [
                ManagementCommand::GetStatus,
                ManagementCommand::GetDiagnostics,
            ] {
                print_response(request(&mut transport, command).await?);
            }
            print_devices(&mut transport).await?;
            print_history(&mut transport).await
        }
        CliCommand::Devices => print_devices(&mut transport).await,
        CliCommand::Destinations => print_destinations(&mut transport).await,
    }
}

use super::*;

#[derive(Debug, Parser)]
#[command(
    name = "fontferry",
    version,
    about = "Cross-platform font update manager"
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
pub(super) enum CliCommand {
    Check(CheckArgs),
    Update(UpdateArgs),
    Doctor,
    Schedule(ScheduleArgs),
    #[cfg(windows)]
    #[command(hide = true)]
    DetachSchedule,
}

#[derive(Debug, Args)]
pub(super) struct CheckArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(super) struct UpdateArgs {
    #[arg(long, required = true)]
    eligible: bool,
    #[arg(long)]
    headless: bool,
}

#[derive(Debug, Args)]
pub(super) struct ScheduleArgs {
    #[arg(long, conflicts_with = "disable", required_unless_present = "disable")]
    enable: bool,
    #[arg(long, conflicts_with = "enable")]
    disable: bool,
}

pub(super) async fn run_cli(command: CliCommand) -> Result<()> {
    #[cfg(windows)]
    if matches!(command, CliCommand::DetachSchedule) {
        // Uninstall must work even with a missing ledger. Never run recovery,
        // rescan fonts, or initialize a new database in the uninstaller.
        let paths = AppPaths::discover()?;
        let _guard = fontferry_core::acquire_operation_lock(&paths.data.join("operations.lock"))?;
        fontferry_platform::remove_daily_schedule()?;
        if paths.database().is_file() && !paths.data.join("font-operation.json").try_exists()? {
            let state = SqliteState::open_app(&paths)?;
            state.set_setting("schedule-enabled", &false)?;
            state.set_setting("schedule-pending", &Option::<bool>::None)?;
        }
        return Ok(());
    }
    let state = create_state()?;
    for warning in &state.source_warnings {
        eprintln!("警告：{}", warning.message);
    }
    state.engine.recover().await?;
    match command {
        CliCommand::Check(arguments) => {
            let statuses = check_all(&state.engine).await;
            if arguments.json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else {
                for status in statuses {
                    match status {
                        Ok(status) => println!(
                            "{}: {} -> {}{}",
                            status.font_id,
                            status.current_version.as_deref().unwrap_or("not installed"),
                            status.available_version.as_deref().unwrap_or("unknown"),
                            if status.update_available {
                                " (update)"
                            } else {
                                ""
                            }
                        ),
                        Err(error) => eprintln!("{error}"),
                    }
                }
            }
        }
        CliCommand::Update(arguments) => {
            let installed_by_id: std::collections::HashMap<_, _> = state
                .state
                .list_installed()
                .await?
                .into_iter()
                .map(|font| (font.font_id.clone(), font))
                .collect();
            let mut failures = 0_u32;
            let mut reminders = Vec::new();
            for font in state.engine.fonts().await {
                let managed = installed_by_id.contains_key(&font.id);
                let observed = state
                    .state
                    .get_observed(&font.id)
                    .await?
                    .is_some_and(|item| {
                        item.manual_version.is_some() || item.detected_version.is_some()
                    });
                if !managed && !observed {
                    continue;
                }
                let status = match state.engine.check_font(&font.id).await {
                    Ok(status) => status,
                    Err(FontFerryError::RateLimited(reason)) => {
                        state.engine.record_deferred(&font.id, &reason).await?;
                        println!("{}: check deferred ({reason})", font.id);
                        continue;
                    }
                    Err(error) => {
                        failures += 1;
                        eprintln!("{}: {error}", font.id);
                        state
                            .engine
                            .record_failure(&font.id, &error.to_string())
                            .await?;
                        continue;
                    }
                };
                super::commands::cache_status(&state.state, &status)?;
                if let Some(issue) = &status.package_issue {
                    failures += 1;
                    state.engine.record_failure(&font.id, issue).await?;
                    continue;
                }
                if !status.update_available || status.current_version.is_none() {
                    continue;
                }
                if managed
                    && status.delivery_policy == DeliveryPolicy::AutoInstall
                    && state.engine.update_mode(&font.id).await? == "automatic"
                {
                    match state.engine.update_installed(&status).await {
                        Ok(Some(installed)) => {
                            println!("{} -> {}", installed.font_id, installed.version)
                        }
                        Ok(None) => {}
                        Err(error) => {
                            failures += 1;
                            eprintln!("{}: {error}", font.id);
                        }
                    }
                } else if state.engine.update_mode(&font.id).await? != "paused" {
                    println!("{}: update available (notification only)", font.id);
                    let key = format!("last-notified:{}", font.id);
                    if !arguments.headless
                        || state.state.get_setting::<String>(&key)? != status.available_version
                    {
                        reminders.push((font.name, key, status.available_version));
                    }
                }
            }
            if arguments.headless && !reminders.is_empty() {
                let summary = format!("{} 个字体有可用更新", reminders.len());
                let body = reminders
                    .iter()
                    .map(|(name, _, _)| name.as_str())
                    .collect::<Vec<_>>()
                    .join("、");
                let notification = notify_rust::Notification::new()
                    .summary(&summary)
                    .body(&body)
                    .appname("FontFerry")
                    .show();
                match notification {
                    Ok(_) => {
                        for (_, key, version) in reminders {
                            state.state.set_setting(&key, &version)?;
                        }
                    }
                    Err(error) => eprintln!("无法发送更新提醒：{error}"),
                }
            }
            if failures > 0 {
                if arguments.headless {
                    let _notification_result = notify_rust::Notification::new()
                        .summary("FontFerry 更新失败")
                        .body(&format!(
                            "{failures} 个更新操作失败，请打开字渡的“记录”查看"
                        ))
                        .appname("FontFerry")
                        .show();
                }
                anyhow::bail!("{failures} update operation(s) failed");
            }
        }
        #[cfg(windows)]
        CliCommand::DetachSchedule => anyhow::bail!("detach-schedule must precede startup"),
        CliCommand::Doctor => {
            println!("data: {}", state.paths.data.display());
            println!("database: {}", state.paths.database().display());
            println!("catalog fonts: {}", state.engine.fonts().await.len());
            println!("platform: {}", std::env::consts::OS);
        }
        CliCommand::Schedule(arguments) => {
            let executable = std::env::current_exe().context("locate executable")?;
            let result = tokio::task::spawn_blocking(move || {
                update_daily_schedule(&state.engine, &state.state, &executable, arguments.enable)
            })
            .await??;
            println!("{result:?}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutations_require_explicit_cli_intent() {
        for args in [
            vec!["schedule"],
            vec!["schedule", "--enable", "--disable"],
            vec!["update"],
            vec!["update", "--headless"],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("fontferry").chain(args)).is_err());
        }
        for flag in ["--enable", "--disable"] {
            assert!(Cli::try_parse_from(["fontferry", "schedule", flag]).is_ok());
        }
        assert!(Cli::try_parse_from(["fontferry", "update", "--eligible", "--headless"]).is_ok());
    }
}

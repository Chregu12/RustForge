use std::{env, fs::File, io::Read};

use rf_ai::converse::{Principal, ScheduleCadence, ScheduleDays, ScheduledTurn, TurnTarget};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{configure, configured_service, invalid, KitResult};

const MAX_CONFIG: u64 = 512 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleConfig {
    name: String,
    connection: String,
    tenant: String,
    owner: String,
    thread: String,
    destination: Value,
    prompt: String,
    time: String,
    zone: String,
    days: ScheduleDays,
}

fn read() -> KitResult<Vec<ScheduledTurn>> {
    let Some(path) = env::var_os("RF_AGENT_SCHEDULE_FILE") else {
        return Ok(Vec::new());
    };
    let mut contents = Vec::new();
    File::open(path)?
        .take(MAX_CONFIG + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_CONFIG {
        return Err(invalid("agent schedule file is too large").into());
    }
    let configs: Vec<ScheduleConfig> = serde_json::from_slice(&contents)?;
    if configs.len() > 256 {
        return Err(invalid("agent schedule file contains too many schedules").into());
    }
    configs
        .into_iter()
        .map(|config| {
            if configure::connection_settings(&config.connection).is_none() {
                return Err(invalid("agent schedule uses an unknown connection").into());
            }
            Ok(ScheduledTurn {
                name: config.name,
                bot: "assistant".into(),
                connection: config.connection,
                target: TurnTarget {
                    principal: Principal::new(config.tenant, config.owner),
                    thread_key: config.thread,
                    destination: config.destination,
                },
                prompt: config.prompt,
                cadence: ScheduleCadence::parse(&config.time, &config.zone, config.days)?,
            })
        })
        .collect()
}

pub(super) fn list() -> KitResult<()> {
    let items = read()?
        .into_iter()
        .map(|turn| {
            json!({
                "bot":turn.bot, "name":turn.name, "connection":turn.connection,
                "time":turn.cadence.time.to_string(), "zone":turn.cadence.time_zone.iana_name(),
                "days":turn.cadence.days,
            })
        })
        .collect::<Vec<_>>();
    println!("{}", serde_json::to_string(&items)?);
    Ok(())
}

pub(super) async fn enqueue(manual: Option<(&str, &str)>) -> KitResult<()> {
    let schedules = read()?;
    if schedules.is_empty() && manual.is_none() {
        println!("[]");
        return Ok(());
    }
    let (service, _) = configured_service(schedules).await?;
    let result = if let Some((name, invocation)) = manual {
        vec![service.run_schedule("assistant", name, invocation).await?]
    } else {
        service.dispatch_schedules_now().await?
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

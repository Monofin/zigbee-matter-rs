//! One explicit radio administration request under the instance's exclusive lock.
use anyhow::{Result, ensure};
use ember_coordinator::{
    admin::{self, Inventory, Request},
    ash::Ezsp,
    interview_log::InterviewReport,
};
use serde::Deserialize;
use std::{
    collections::BTreeSet, fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    version: u8,
    request: Request,
}

pub fn load(path: &Path) -> Result<Plan> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "admin plan must be a regular file"
    );
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65536, "admin plan exceeds 64 KiB");
    let plan: Plan = serde_json::from_slice(&bytes)?;
    ensure!(plan.version == 1, "unsupported admin plan version");
    Ok(plan)
}

pub fn inventory(
    dir: &Path,
    sources: &[crate::sources::Source],
    service_interviews: &[String],
    plan: &Plan,
) -> Result<Inventory> {
    let names: BTreeSet<_> = sources
        .iter()
        .filter_map(|s| s.interview.as_ref())
        .chain(service_interviews)
        .collect();
    let mut inventory = Inventory::default();
    for name in names {
        ensure!(
            Path::new(name).components().count() == 1 && !matches!(name.as_str(), "." | ".."),
            "interview must be a file in the instance directory"
        );
        inventory.insert(&InterviewReport::open(&dir.join(name))?)?;
    }
    plan.request.validate(&inventory)?;
    Ok(inventory)
}

pub async fn run(radio: &mut Ezsp<'_>, inventory: &Inventory, plan: &Plan) -> Result<()> {
    let response = admin::execute(
        radio,
        inventory,
        &plan.request,
        Duration::from_secs(60),
        &mut |_| Ok(()),
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    ensure!(
        !matches!(
            response.outcome,
            admin::Outcome::Rejected | admin::Outcome::Indeterminate
        ),
        "administration was not confirmed; inspect the structured result before retrying"
    );
    Ok(())
}

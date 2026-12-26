use anyhow::Context;
use std::{collections::BTreeSet, path::PathBuf};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let names = args
        .next()
        .context("usage: marble-plan <comma-separated-modules> <dir>...")?
        .split(',')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let dirs = args.map(PathBuf::from).collect::<Vec<_>>();
    for p in skyward_modules::priority_plan(&dirs, &names, &BTreeSet::new())? {
        println!("{}", p.display())
    }
    Ok(())
}

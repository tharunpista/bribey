//! `bribey ceo "REQUEST"`: the CEO on the current folder. Its lead is the strongest ranked model here; a paid one
//! needs `ceo_daily_cap_usd`. `--local` keeps to the in-process model.

use std::time::Duration;

use bribey_harness::company::{self, ceo, learning, library, specialists};
use bribey_providers::{default_profiles, route, Access, Profile, ProviderModel, Wire};

use crate::{run_cmd, tui};

pub fn run(args: &[String]) -> Result<i32, String> {
    if maintenance(args) {
        return manage(args);
    }
    let (mut words, mut local) = (Vec::new(), false);
    for a in args {
        match a.as_str() {
            "--local" => local = true,
            "--allow-unsandboxed-checks" => bribey_harness::verify::allow_unsandboxed(),
            a if a.starts_with("--") => return Err(format!("unknown option {a}")),
            a => words.push(a),
        }
    }
    if words.is_empty() {
        return Err("usage: bribey ceo [--local] \"REQUEST\"".into());
    }
    let project = std::env::current_dir().map_err(|e| e.to_string())?;
    // The whole project is copied for the run.
    if project.parent().is_none() || bribey_providers::keys::user_home().is_some_and(|h| h == project) {
        return Err("run `bribey ceo` inside a project folder, not your home or root folder".into());
    }
    let dir = company::dir().ok_or("no settings folder; set BRIBEY_HOME")?;
    let paid = ceo::paid_settings(dir.parent().ok_or("no settings folder")?)?;
    let route = if local { local_route()? } else { lead()? };
    route.ready().map_err(|e| format!("{} is not ready: {e}", route.name))?;
    let approved: Vec<String> = library::approved(&dir)?.0.into_iter().map(|s| s.meta.name).collect();
    let (team, errors) = specialists::load(&dir, &approved)?;
    errors.iter().for_each(|e| eprintln!("warning: {e}"));
    let protected = ["Cargo.toml", "package.json", "pyproject.toml"].iter().filter(|f| project.join(f).is_file()).map(|f| format!("ro:{f}")).collect();
    let cancel = run_cmd::cancel_on_ctrl_c();
    let mut planner = ProviderModel::new(route.clone(), Duration::from_secs(600));
    let mut worker = ProviderModel::for_actions(route.clone(), Duration::from_secs(600));
    planner.cancel = Some(cancel.clone());
    worker.cancel = Some(cancel.clone());
    let cfg = ceo::Config {
        company: &dir,
        project: &project,
        route: &route,
        paid,
        specialists: &team,
        allowed: tui::editable(&project)?,
        protected,
        cargo_prefix: tui::rustup_env(),
        cancel,
    };
    let report = ceo::run(&cfg, &words.join(" "), &mut planner, &mut worker)?;
    for (role, model, calls) in [("CEO", &planner, report.ceo_calls), ("specialist", &worker, report.worker_calls)] {
        if calls > 0 {
            println!("{role}: {}", route.served_line(model.served_by.as_deref()));
        }
    }
    println!("{}: {}", if report.done { "DONE" } else { "NEEDS-HUMAN" }, report.reason);
    if !report.detail.is_empty() {
        println!("{}", bribey_harness::tools::visible_text(&report.detail));
    }
    if !report.not_restored.is_empty() {
        println!("could NOT restore: {}", report.not_restored.join(", "));
    }
    match &report.patch {
        Some(p) => println!("your files are unchanged; the verified patch is {}", p.display()),
        None => println!("nothing was written to your files by the CEO"),
    }
    println!("model calls: {} CEO + {} specialist, {} attempt(s)", report.ceo_calls, report.worker_calls, report.attempts);
    Ok(if report.done { 0 } else { 1 })
}

fn local_route() -> Result<Profile, String> {
    default_profiles().into_iter().find(|p| p.access == Access::Local && p.wire == Wire::Gguf).ok_or_else(|| "no in-process local route is configured".into())
}

/// The top-ranked model this machine can reach. Asking the vendor CLIs for their models is not a model call.
fn lead() -> Result<Profile, String> {
    let candidates = route::candidates();
    for m in route::unranked(&candidates) {
        println!("unranked, never the lead: {m}");
    }
    let choice = route::pick_lead(&candidates, &route::probe_cache(), route::now())?;
    println!("lead: {}", choice.reason);
    if let Some(w) = &choice.warning {
        println!("warning: {w}");
    }
    Ok(choice.profile)
}

pub fn maintenance(args: &[String]) -> bool {
    matches!(args.first().map(String::as_str), Some("--approve-skill" | "--create" | "--brief" | "--status" | "--learn"))
}

fn manage(args: &[String]) -> Result<i32, String> {
    let dir = company::dir().ok_or("no settings folder; set BRIBEY_HOME")?;
    match args {
        [flag, name, reviewer] if flag == "--approve-skill" => {
            library::approve(&dir, name, reviewer)?;
            println!("Approved {name}. Add it to the skills list of the specialists that need it.");
        }
        [flag, template, name] if flag == "--create" => {
            learning::create(&dir, template, name)?;
            println!("Created {name}. Check its tools and acceptance checks in {}/specialists/{name}.toml", dir.display());
        }
        [flag, words @ ..] if flag == "--brief" => {
            let request = words.join(" ");
            company::work::check_request(&request)?;
            let project = std::env::current_dir().map_err(|e| e.to_string())?;
            println!("{}", bribey_harness::tools::visible_text(&learning::brief(&project, &request)));
        }
        [flag] if matches!(flag.as_str(), "--status" | "--learn") => {
            let lines=learning::review(&dir,flag=="--learn")?;
            if lines.is_empty(){println!("No specialists. Use bribey ceo --create rust backend");}
            for line in lines {println!("{}",bribey_harness::tools::visible_text(&line));}
            let project=std::env::current_dir().map_err(|e|e.to_string())?;
            println!("{}",learning::recall(&dir,&project));
        }
        _ => return Err("usage: bribey ceo --approve-skill NAME REVIEWER | --create rust|web|review NAME | --brief REQUEST | --status | --learn".into()),
    }
    Ok(0)
}

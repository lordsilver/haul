use challenge_solver::{DEFAULT_TUNNEL, Options};
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage: challenge-sites [list] [--tunnel] [--proxy url] [--wait seconds] [--synthetic] [--only substring]";
const DEFAULT_LIST: &str = "tests/sites.txt";

struct Site {
    url: String,
    status: u16,
    marker: String,
}

fn parse(text: &str) -> Result<Vec<Site>, String> {
    let mut sites = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.splitn(3, '|').map(str::trim).collect();
        let [url, status, marker] = fields.as_slice() else {
            return Err(format!(
                "line {}: expected 'url | status | marker'",
                number + 1
            ));
        };
        sites.push(Site {
            url: url.to_string(),
            status: status
                .parse()
                .map_err(|_| format!("line {}: {status} is not a status", number + 1))?,
            marker: marker.to_string(),
        });
    }
    Ok(sites)
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let flag = |name: &str| {
        arguments
            .iter()
            .position(|argument| argument == name)
            .and_then(|index| arguments.get(index + 1))
            .cloned()
    };
    let list = arguments
        .first()
        .filter(|first| !first.starts_with('-'))
        .cloned()
        .unwrap_or_else(|| DEFAULT_LIST.to_string());
    let text = match std::fs::read_to_string(&list) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("error read {list}: {error}");
            return ExitCode::from(2);
        }
    };
    let sites = match parse(&text) {
        Ok(sites) => sites,
        Err(reason) => {
            eprintln!("error {list}: {reason}");
            return ExitCode::from(2);
        }
    };
    let only = flag("--only");
    let wait = flag("--wait")
        .and_then(|value| value.parse().ok())
        .map(Duration::from_secs_f64);
    let proxy = flag("--proxy").or_else(|| {
        arguments
            .iter()
            .any(|argument| argument == "--tunnel")
            .then(|| DEFAULT_TUNNEL.to_string())
    });
    let synthetic = arguments.iter().any(|argument| argument == "--synthetic");

    let mut failures = 0;
    let mut ran = 0;
    for site in &sites {
        if only
            .as_ref()
            .is_some_and(|needle| !site.url.contains(needle.as_str()))
        {
            continue;
        }
        let mut options = Options::new(site.url.clone());
        if let Some(wait) = wait {
            options = options.with_wait(wait);
        }
        if let Some(proxy) = &proxy {
            options = options.with_proxy(proxy.clone());
        }
        if synthetic {
            options = options.with_synthetic_identity();
        }
        ran += 1;
        match challenge_solver::solve(&options) {
            Ok(outcome) => {
                let status_ok = outcome.status == site.status;
                let marker_ok = outcome.body.contains(&site.marker);
                let verdict = if status_ok && marker_ok { "ok" } else { "bad" };
                if verdict == "bad" {
                    failures += 1;
                }
                println!(
                    "{verdict:4} {:40} {} in {:.1} s, {} bytes, {}",
                    site.url,
                    outcome.status,
                    outcome.elapsed.as_secs_f64(),
                    outcome.body.len(),
                    outcome.verdict
                );
                if !status_ok {
                    println!("     expected status {}", site.status);
                }
                if !marker_ok {
                    println!("     expected body to contain {:?}", site.marker);
                }
            }
            Err(error) => {
                failures += 1;
                println!("bad  {:40} {error}", site.url);
            }
        }
    }
    println!("{} of {ran} sites ok", ran - failures);
    if failures == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

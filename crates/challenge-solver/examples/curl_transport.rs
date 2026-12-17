use challenge_solver::{HttpRequest, HttpResponse, Options, Reply, Transport};
use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

struct CurlTransport {
    proxy: Option<String>,
    counter: AtomicU64,
}

impl Transport for CurlTransport {
    fn dispatch(&self, request: HttpRequest, reply: Reply) {
        let proxy = self.proxy.clone();
        let scratch = std::env::temp_dir().join(format!(
            "cf-curl-{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        std::thread::spawn(move || match run(&request, &proxy, &scratch) {
            Ok(response) => reply.respond(response),
            Err(reason) => reply.fail(reason),
        });
    }
}

fn run(
    request: &HttpRequest,
    proxy: &Option<String>,
    scratch: &std::path::Path,
) -> Result<HttpResponse, String> {
    let dump = scratch.with_extension("headers");
    let payload = scratch.with_extension("body");
    let mut command = Command::new("curl");
    command
        .arg("-sS")
        .arg("--http2")
        .arg("--no-compressed")
        .arg("-D")
        .arg(&dump)
        .arg("-X")
        .arg(&request.method);
    if let Some(proxy) = proxy {
        command.arg("-x").arg(proxy);
    }
    for (name, value) in &request.headers {
        command.arg("-H").arg(format!("{name}: {value}"));
    }
    if let Some(body) = &request.body {
        std::fs::write(&payload, body).map_err(|error| error.to_string())?;
        command
            .arg("--data-binary")
            .arg(format!("@{}", payload.display()));
    }
    let output = command
        .arg(&request.url)
        .output()
        .map_err(|error| error.to_string())?;
    let headers = std::fs::read_to_string(&dump).unwrap_or_default();
    let _ = std::fs::remove_file(&dump);
    let _ = std::fs::remove_file(&payload);
    if !output.status.success() {
        return Err(format!(
            "curl {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let blocks: Vec<&str> = headers
        .split("\r\n\r\n")
        .filter(|block| !block.trim().is_empty())
        .collect();
    let block = blocks.last().copied().unwrap_or_default();
    let mut lines = block.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("no status line for {}", request.url))?;
    let pairs = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    Ok(HttpResponse::new(status, pairs, output.stdout))
}

fn main() {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://graph.vshield.pro/".into());
    let transport = Arc::new(CurlTransport {
        proxy: std::env::var("CF_CURL_PROXY").ok(),
        counter: AtomicU64::new(0),
    });
    let options = Options::new(url).with_transport(transport);
    match challenge_solver::solve(&options) {
        Ok(outcome) => {
            println!("{}", outcome.body.trim_end());
            eprintln!(
                "HTTP {} after {:.0} ms, {}",
                outcome.status,
                outcome.elapsed.as_secs_f64() * 1000.0,
                outcome.verdict
            );
            if let Some(cookie) = outcome.clearance.cookie("cf_clearance") {
                eprintln!(
                    "cf_clearance {} chars for {}",
                    cookie.len(),
                    outcome.clearance.host
                );
            }
            let _ = std::io::stdout().flush();
        }
        Err(error) => {
            eprintln!("error {error}");
            std::process::exit(1);
        }
    }
}

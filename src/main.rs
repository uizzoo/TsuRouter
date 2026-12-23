use std::path::PathBuf;
use tsurouter::model::AppState;
use tsurouter::server::{serve, App};
use tsurouter::store::Store;

fn usage() -> ! {
    eprintln!("TsuRouter — unified tsubasa + Concord side-router manager\n\n\
USAGE:\n  tsurouter serve [--data DIR] [--listen ADDR]   (default data /var/lib/tsurouter, listen 0.0.0.0:9091)\n\
  tsurouter check [--data DIR]                   validate state + render configs\n\
  tsurouter render-concord [--data DIR]          print generated Concord YAML\n\
  tsurouter diagnostics [--data DIR]             print system/core diagnostics JSON\n\
  tsurouter import [--data DIR] <link...>        import tsubasa/proxy links\n\
  tsurouter import-profile [--data DIR] [--activate] <file.yaml> [name]\n\
  tsurouter list-profiles [--data DIR]           list managed YAML profile files\n\
  tsurouter hash-password                        read password from stdin, print PBKDF2 record\n\
  tsurouter backup [--data DIR]                  print backup JSON (contains secrets!)\n");
    std::process::exit(2);
}

fn arg_value(args: &[String], key: &str, default: &str) -> String {
    args.windows(2).find(|w| w[0] == key).map(|w| w[1].clone())
        .unwrap_or_else(|| default.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("serve");
    let data = PathBuf::from(arg_value(&args, "--data",
        &std::env::var("TSUROUTER_DATA").unwrap_or_else(|_| "/var/lib/tsurouter".into())));
    let run = |f: &dyn Fn(&Store) -> Result<(), String>| -> Result<(), String> {
        let store = Store::open(&data)?;
        f(&store)
    };
    let result: Result<(), String> = match cmd {
        "serve" => run(&|store| {
            let listen = arg_value(&args, "--listen",
                &std::env::var("TSUROUTER_LISTEN").unwrap_or_else(|_| "0.0.0.0:9091".into()));
            let app = App::new(store.clone());
            let state: AppState = store.snapshot();
            if state.settings.auto_start_cores && !state.admin_password_hash.is_empty() {
                if let Err(e) = app.cores.lock().unwrap().start_all(&state) {
                    eprintln!("core start deferred: {e}");
                }
            }
            serve(app, &listen)
        }),
        "check" => run(&|store| {
            let state = store.snapshot();
            state.validate()?;
            let yaml = tsurouter::concord::render_concord_yaml(&state)?;
            let eps = tsurouter::concord::tsubasa_endpoints(&state);
            println!("OK: {} tsubasa nodes, {} proxy nodes, {} groups, {} rules; concord YAML {} bytes",
                state.tsubasa_nodes.len(), state.proxy_nodes.len(),
                state.groups.len(), state.rules.len(), yaml.len());
            for (node, ep) in state.tsubasa_nodes.iter().filter(|n| n.enabled).zip(&eps) {
                let toml = tsurouter::concord::render_yamabiko_toml(node, ep);
                println!("  yamabiko {} -> socks5://127.0.0.1:{} (config {} bytes)",
                    node.name, ep.socks_port, toml.len());
            }
            Ok(())
        }),
        "render-concord" => run(&|store| {
            println!("{}", tsurouter::concord::render_concord_yaml(&store.snapshot())?);
            Ok(())
        }),
        "diagnostics" => run(&|store| {
            println!("{}", serde_json::to_string_pretty(
                &tsurouter::cores::diagnostics(&store.snapshot())).unwrap());
            Ok(())
        }),
        "import" => run(&|store| {
            let links: Vec<String> = args.iter().skip(1)
                .filter(|a| a.contains("://")).cloned().collect();
            if links.is_empty() { return Err("没有可导入的链接".into()); }
            let (nodes, proxies, errs) =
                tsurouter::tsubasa::parse_mixed_subscription(&links.join("\n"));
            let mut added = (0, 0);
            store.update(|s| {
                added = tsurouter::tsubasa::import_tsubasa_nodes(s, nodes, "manual");
                for p in proxies { s.proxy_nodes.push(p); }
                Ok(())
            })?;
            println!("imported: tsubasa +{}/~{}, errors: {:?}", added.0, added.1, errs);
            Ok(())
        }),
        "import-profile" => run(&|store| {
            let positional: Vec<String> = {
                let mut out = Vec::new(); let mut skip = false;
                for a in args.iter().skip(1) {
                    if skip { skip = false; continue; }
                    if a == "--data" || a == "--listen" { skip = true; continue; }
                    if a.starts_with("--") { continue; }
                    out.push(a.clone());
                }
                out
            };
            let file = positional.first().cloned()
                .ok_or("用法: tsurouter import-profile [--activate] <file.yaml> [name]")?;
            let content = std::fs::read_to_string(&file)
                .map_err(|e| format!("读取 {file} 失败: {e}"))?;
            let summary = tsurouter::profile::profile_summary(&content)?;
            let filename = std::path::Path::new(&file).file_name()
                .map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "profile.yaml".into());
            let name = positional.get(1).cloned().unwrap_or_else(|| filename.clone());
            let activate = args.iter().any(|a| a == "--activate");
            let profile = tsurouter::model::ProfileFile {
                id: tsurouter::tsubasa::new_id("prof"), name, filename, content,
                source: "path".into(), ..Default::default() };
            let id = profile.id.clone();
            store.update(|s| {
                s.profiles.push(profile);
                if activate { s.active_profile_id = Some(id.clone()); }
                Ok(())
            })?;
            println!("profile imported: {id} activate={activate} summary={summary}");
            Ok(())
        }),
        "list-profiles" => run(&|store| {
            let state = store.snapshot();
            for p in &state.profiles {
                let active = state.active_profile_id.as_deref() == Some(&p.id);
                println!("{} {} {} ({})", if active { "*" } else { " " }, p.id, p.name, p.filename);
            }
            Ok(())
        }),
        "hash-password" => {
            use std::io::Read;
            let mut pw = String::new();
            std::io::stdin().read_to_string(&mut pw).map_err(|e| e.to_string())
                .map(|_| println!("{}", tsurouter::auth::hash_password(pw.trim_end_matches(['\n', '\r']))))
        }
        "backup" => run(&|store| { println!("{}", store.backup_json()?); Ok(()) }),
        "-h" | "--help" | "help" => usage(),
        other => { eprintln!("unknown command: {other}"); usage(); }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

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
  tsurouter backup [--data DIR]                  print backup JSON (contains secrets!)\n  tsurouter menu [--data DIR]                    interactive SSH menu\n");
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
            if state.settings.auto_start_cores {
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

        "menu" => run(&|store| menu(store)),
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

fn menu(store: &Store) -> Result<(), String> {
    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    loop {
        let state = store.snapshot();
        println!("\n=== TsuRouter 菜单 ===");
        let ctrl_show = if state.active_profile_id.is_some() {
            tsurouter::profile::profile_controller(&state)
                .map(|(c, _)| c).unwrap_or_else(|| "YAML 未设置".into())
        } else { state.settings.concord_controller.clone() };
        println!("面板: {} | controller: {} (zashboard 用, secret 见下)",
            if state.settings.panel_enabled { "开" } else { "关(裸核)" }, ctrl_show);
        println!("tsubasa 节点 {} 个, YAML 配置 {} 个{}", state.tsubasa_nodes.len(),
            state.profiles.len(),
            if state.active_profile_id.is_some() { " (已激活)" } else { "" });
        println!("1) 导入 tsubasa 节点链接");
        println!("2) 查看节点");
        println!("3) 导入并激活 YAML 配置文件");
        println!("4) 查看状态/诊断");
        println!("5) 显示 zashboard 连接信息 (controller + secret)");
        println!("6) 开关 Web 面板 (当前: {})", if state.settings.panel_enabled { "开" } else { "关" });
        println!("7) 渲染检查 Concord 配置 (不写正式配置)");
        println!("0) 退出");
        print!("选择: "); std::io::stdout().flush().ok();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 { break; }
        let ask = |prompt: &str| -> String {
            print!("{prompt}"); std::io::stdout().flush().ok();
            let mut l = String::new();
            std::io::stdin().lock().read_line(&mut l).ok();
            l.trim().to_string()
        };
        match line.trim() {
            "1" => {
                let link = ask("粘贴 tsubasa:// 链接: ");
                let (nodes, _, errs) = tsurouter::tsubasa::parse_mixed_subscription(&link);
                if nodes.is_empty() {
                    println!("没有解析到 tsubasa 节点, 错误: {:?}", errs);
                } else {
                    let mut added = (0, 0);
                    store.update(|s| { added = tsurouter::tsubasa::import_tsubasa_nodes(s, nodes, "menu"); Ok(()) })?;
                    println!("已导入 新增 {} / 更新 {} 个节点{}", added.0, added.1,
                        if errs.is_empty() { String::new() } else { format!(", 错误: {:?}", errs) });
                    println!("重启服务生效: systemctl restart tsurouter");
                }
            }
            "2" => for n in &state.tsubasa_nodes {
                println!("- {} {} look={} paths={} {}", n.name, n.server, n.look,
                    n.advanced.paths.unwrap_or(4), if n.enabled { "启用" } else { "停用" });
            },
            "3" => {
                let file = ask("YAML 文件路径: ");
                let content = std::fs::read_to_string(&file)
                    .map_err(|e| format!("读取 {file} 失败: {e}"))?;
                let summary = tsurouter::profile::profile_summary(&content)?;
                let filename = std::path::Path::new(&file).file_name()
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "profile.yaml".into());
                let profile = tsurouter::model::ProfileFile {
                    id: tsurouter::tsubasa::new_id("prof"),
                    name: filename.clone(), filename, content,
                    source: "path".into(), ..Default::default() };
                let id = profile.id.clone();
                store.update(|s| { s.profiles.push(profile);
                    s.active_profile_id = Some(id.clone()); Ok(()) })?;
                println!("已激活: {summary}\n重启服务生效: systemctl restart tsurouter");
            }
            "4" => {
                println!("{}", serde_json::to_string_pretty(
                    &tsurouter::cores::diagnostics(&state)).unwrap());
                // Live checks against the running cores (separate process).
                let (ctrl, secret) = if state.active_profile_id.is_some() {
                    match tsurouter::profile::profile_controller(&state) {
                        Some((bind, sec)) => (tsurouter::profile::controller_dial_addr(&bind),
                            if sec.is_empty() { None } else { Some(sec) }),
                        None => (String::new(), None),
                    }
                } else {
                    (state.settings.controller_dial_addr(), Some(state.concord_secret.clone()))
                };
                match tsurouter::cores::http_get_json(&ctrl, "/version",
                        secret.as_deref()) {
                    Ok(v) => println!("Concord controller ({ctrl}): 可达, version={}",
                        v.get("version").and_then(|x| x.as_str()).unwrap_or("?")),
                    Err(e) => println!("Concord controller ({ctrl}): 不可达 ({e})"),
                }
                for ep in tsurouter::concord::tsubasa_endpoints(&state) {
                    match tsurouter::cores::http_get_json(
                            &format!("127.0.0.1:{}", ep.control_port), "/status", None) {
                        Ok(v) => println!("yamabiko {} (socks 127.0.0.1:{}): 控制面可达 active={} version={}",
                            ep.name, ep.socks_port,
                            v.get("active").and_then(|x| x.as_str()).unwrap_or("?"),
                            v.get("version").and_then(|x| x.as_str()).unwrap_or("?")),
                        Err(e) => println!("yamabiko {} (socks 127.0.0.1:{}): 控制面不可达 ({e})",
                            ep.name, ep.socks_port),
                    }
                }
            }
            "5" => {
                // With a YAML profile active, zashboard uses the YAML's own
                // external-controller/secret exactly as written.
                let (bind, secret) = if state.active_profile_id.is_some() {
                    match tsurouter::profile::profile_controller(&state) {
                        Some(v) => v,
                        None => {
                            println!("当前 YAML 没有 external-controller, zashboard 无法连接;");
                            println!("需要在 YAML 里自行添加 external-controller 和 secret。");
                            continue;
                        }
                    }
                } else {
                    (state.settings.concord_controller.clone(), state.concord_secret.clone())
                };
                let port = bind.rsplit(':').next().unwrap_or("9090");
                println!("zashboard 后端地址: http://<LXC-IP>:{port}  (controller 监听 {bind})");
                println!("secret: {secret}");
                println!("注意: secret 不要截图外发; 能拿到它的人可通过 controller 控制节点切换。");
            }
            "6" => {
                let now_on = !state.settings.panel_enabled;
                store.update(|s| { s.settings.panel_enabled = now_on; Ok(()) })?;
                println!("面板已{}, 重启服务生效: systemctl restart tsurouter",
                    if now_on { "打开" } else { "关闭 (裸核模式, zashboard + 本菜单管理)" });
            }
            "7" => {
                let yaml = tsurouter::concord::render_concord_yaml(&state)?;
                println!("渲染 OK, {} bytes, controller={}, socks5 出口 {} 个",
                    yaml.len(), ctrl_show,
                    yaml.matches("\"type\": \"socks5\"").count());
            }
            "0" | "" => break,
            _ => println!("无效选择"),
        }
    }
    Ok(())
}

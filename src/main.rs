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

/// Menu often runs as root; files it creates under the data dir must stay
/// readable by the service user (owner of the data dir).
fn chown_to_data_owner(data_dir: &std::path::Path, target: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::metadata(data_dir) {
            let _ = std::process::Command::new("chown")
                .arg("-R").arg(format!("{}:{}", md.uid(), md.gid()))
                .arg(target).status();
        }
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
        println!("8) 下载/更新 zashboard 面板 (Concord 裸核 /ui)");
        println!("9) 生成自签证书 (Concord 入站节点用)");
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
            "8" => {
                // Concord serves external-ui from its home dir but does not
                // download it (external-ui-url unsupported): fetch zashboard
                // here into <data>/concord-home/ui.
                let ui_dir = store.dir.join("concord-home").join("ui");
                let url = "https://github.com/Zephyruso/zashboard/releases/latest/download/dist-no-fonts.zip";
                println!("下载 zashboard: {url}");
                let zip = std::env::temp_dir().join("zashboard-dist.zip");
                let dl = std::process::Command::new("curl")
                    .args(["-fL", "--connect-timeout", "15", "-o"])
                    .arg(&zip).arg(url).status();
                match dl {
                    Ok(st) if st.success() => {
                        let _ = std::fs::remove_dir_all(&ui_dir);
                        std::fs::create_dir_all(&ui_dir).map_err(|e| e.to_string())?;
                        let un = std::process::Command::new("python3")
                            .args(["-c", "import sys,zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])"])
                            .arg(&zip).arg(&ui_dir).status();
                        match un {
                            Ok(st) if st.success() && ui_dir.join("index.html").exists() => {
                                chown_to_data_owner(&store.dir, &store.dir.join("concord-home"));
                                println!("zashboard 已装到 {}", ui_dir.display());
                                println!("在你的 YAML 顶层加两行 (已有则不用):");
                                println!("  external-ui: ui");
                                println!("  external-ui-name: zashboard");
                                println!("重启服务后打开 http://<LXC-IP>:<controller端口>/ui/");
                            }
                            _ => println!("解压失败, 请确认 python3 可用后重试"),
                        }
                    }
                    _ => println!("下载失败, 请检查网络后重试 (也可手动下载 dist-no-fonts.zip 解压到 {})",
                        ui_dir.display()),
                }
            }
            "9" => {
                let name = ask("证书域名或 IP (回车=随机域名): ");
                let name = if name.is_empty() {
                    let rand: String = tsurouter::auth::random_token()
                        .chars().take(12).collect();
                    format!("{rand}.example.com")
                } else { name };
                println!("证书域名: {name}");
                // Concord only reads certificate files inside its home
                // directory; a path outside (e.g. /etc/concord/certs)
                // silently skips the listener.
                let default_dir = store.dir.join("concord-home").join("certs");
                let dir = ask(&format!("证书目录 (回车={}): ", default_dir.display()));
                let cert_dir = if dir.is_empty() {
                    default_dir
                } else { std::path::PathBuf::from(dir) };
                let cert_dir = match std::fs::create_dir_all(&cert_dir) {
                    Ok(()) => cert_dir,
                    Err(_) => {
                        let fallback = store.dir.join("certs");
                        std::fs::create_dir_all(&fallback).map_err(|e| e.to_string())?;
                        println!("{} 不可写, 改存 {}", cert_dir.display(), fallback.display());
                        fallback
                    }
                };
                let cert = cert_dir.join("self-signed.crt");
                let key = cert_dir.join("self-signed.key");
                let san = if name.parse::<std::net::IpAddr>().is_ok() {
                    format!("IP:{name}")
                } else { format!("DNS:{name}") };
                let st = std::process::Command::new("openssl")
                    .args(["req", "-x509", "-newkey", "ec", "-pkeyopt",
                        "ec_paramgen_curve:prime256v1", "-keyout"])
                    .arg(&key).arg("-out").arg(&cert)
                    .args(["-days", "3650", "-nodes", "-subj",
                        &format!("/CN={name}"), "-addext",
                        &format!("subjectAltName={san}")])
                    .status();
                match st {
                    Ok(st) if st.success() => {
                        chown_to_data_owner(&store.dir, &cert_dir);
                        println!("证书: {}", cert.display());
                        println!("私钥: {}", key.display());
                        if let Ok(out) = std::process::Command::new("openssl")
                            .args(["x509", "-in"]).arg(&cert)
                            .args(["-noout", "-fingerprint", "-sha256"]).output() {
                            println!("{}", String::from_utf8_lossy(&out.stdout).trim());
                        }
                        println!("在 Concord 入站 (listeners) 里引用 (证书必须在 Concord home 内):");
                        println!("    certificate: certs/self-signed.crt");
                        println!("    private-key: certs/self-signed.key");
                        println!("客户端用 skip-cert-verify 或上面的 SHA256 指纹校验。");
                    }
                    _ => println!("生成失败, 请确认 openssl 已安装 (apt-get install -y openssl)"),
                }
            }
            "0" | "" => break,
            _ => println!("无效选择"),
        }
    }
    Ok(())
}

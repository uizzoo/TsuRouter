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
    // Read-only commands must not rewrite state.json (not even
    // load-time fixups): they open without persisting anything.
    let run_readonly = |f: &dyn Fn(&Store) -> Result<(), String>| -> Result<(), String> {
        let store = Store::open_readonly(&data)?;
        f(&store)
    };
    let result: Result<(), String> = match cmd {
        "serve" => {
            // Install signal handlers before opening the store /
            // starting anything, so a SIGTERM/SIGHUP arriving during
            // startup is honoured instead of killing us mid-init
            // with cores half-started.
            shutdown::install();
            run(&|store| {
            let listen = arg_value(&args, "--listen",
                &std::env::var("TSUROUTER_LISTEN").unwrap_or_else(|_| "0.0.0.0:9091".into()));
            serve_cmd(store, &listen)
            })
        }
        "check" => run_readonly(&|store| {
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
        "render-concord" => run_readonly(&|store| {
            println!("{}", tsurouter::concord::render_concord_yaml(&store.snapshot())?);
            Ok(())
        }),
        "diagnostics" => run_readonly(&|store| {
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
        "list-profiles" => run_readonly(&|store| {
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
        "backup" => run_readonly(&|store| { println!("{}", store.backup_json()?); Ok(()) }),
        "-h" | "--help" | "help" => usage(),
        other => { eprintln!("unknown command: {other}"); usage(); }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// SIGTERM/SIGINT flag. No libc dependency: declare signal(2)/_exit(2)
/// directly (both are in the libc std already links). The handler only
/// touches an atomic, which is async-signal-safe; a second signal
/// force-exits in case stop_all wedges.
#[cfg(unix)]
mod shutdown {
    use std::sync::atomic::{AtomicBool, Ordering};
    static REQUESTED: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_signal(_sig: i32) {
        if REQUESTED.swap(true, Ordering::SeqCst) {
            unsafe { _exit(130) }
        }
    }
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
        fn _exit(status: i32) -> !;
    }
    pub fn install() {
        unsafe {
            signal(1, on_signal as *const () as usize); // SIGHUP (terminal/systemd hangup)
            signal(2, on_signal as *const () as usize); // SIGINT
            signal(15, on_signal as *const () as usize); // SIGTERM
        }
    }
    pub fn requested() -> bool { REQUESTED.load(Ordering::SeqCst) }
}
#[cfg(not(unix))]
mod shutdown {
    pub fn install() {}
    pub fn requested() -> bool { false }
}

/// Stop cores with a total deadline: each child gets up to ~4s in
/// stop(), so many yamabiko processes stopping sequentially (or one
/// wedged in uninterruptible sleep) could otherwise hang shutdown
/// until systemd SIGKILLs us — leaving TUN/routes behind. After the
/// deadline we exit anyway; a second signal still force-exits sooner.
fn stop_cores(app: &std::sync::Arc<App>, timeout_exit: i32) {
    let app = app.clone();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        // Cleanup must run even if a panicked thread poisoned the lock.
        let mut cores = app.cores.lock()
            .unwrap_or_else(|e| e.into_inner());
        cores.stop_all();
        let _ = tx.send(());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            eprintln!("warning: stopping cores exceeded 30s, exiting anyway");
            std::process::exit(timeout_exit);
        }
    }
}

/// Identity probe: a bare TCP connect cannot tell our panel from a
/// foreign process that grabbed the port in the race between the
/// pre-bind probe and serve()'s bind. Require an HTTP response
/// carrying the TsuRouter marker (panel index and bare-core page
/// both have it) before starting any core.
fn panel_identity_ok(addr: &std::net::SocketAddr) -> bool {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(
        addr, std::time::Duration::from_millis(300)) else { return false };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(500)));
    if stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err() { return false; }
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(9).any(|w| w == b"TsuRouter") { return true; }
                if buf.len() > 16384 { break; }
            }
            Err(_) => break,
        }
    }
    buf.windows(9).any(|w| w == b"TsuRouter")
}

/// Bind first, cores second: serve() owns the listener, so run it on a
/// thread and only start cores once the panel port accepts connections.
/// If the port is taken, serve() errors before any core exists — no
/// orphaned Concord/yamabiko holding TUN/routes with no panel. On
/// SIGTERM/SIGINT (systemd stop, Ctrl-C) stop_all runs before exit.
fn serve_cmd(store: &Store, listen: &str) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    use std::time::{Duration, Instant};
    shutdown::install(); // already installed in main(); idempotent
    // Pre-bind probe: fail before any core starts if the port is taken.
    // serve() (in server.rs) owns binding, so we cannot hand it this
    // listener; the tiny race before serve() re-binds is covered by
    // the identity probe below — cores only start once the port
    // answers as TsuRouter, never for a foreign holder.
    match std::net::TcpListener::bind(listen) {
        Ok(probe) => drop(probe),
        Err(e) => return Err(format!("监听 {listen} 失败: {e}")),
    }
    let app = App::new(store.clone());
    let probe_addr = listen.to_socket_addrs()
        .map_err(|e| format!("监听地址 {listen} 无效: {e}"))?
        .next().ok_or_else(|| format!("监听地址 {listen} 无法解析"))?;
    let probe_addr = if probe_addr.ip().is_unspecified() {
        std::net::SocketAddr::new(
            if probe_addr.is_ipv6() {
                std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            } else {
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            },
            probe_addr.port())
    } else { probe_addr };
    let server = {
        let app = app.clone();
        let listen = listen.to_string();
        std::thread::spawn(move || serve(app, &listen))
    };
    // Wait until the listener is up (normally milliseconds; the core
    // watchdog inside serve() first ticks at 5s, after this returns).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if shutdown::requested() {
            stop_cores(&app, 0);
            return Ok(());
        }
        if server.is_finished() {
            return server.join().unwrap_or_else(|_| Err("panel thread panicked".into()));
        }
        if panel_identity_ok(&probe_addr) {
            break;
        }
        if Instant::now() >= deadline {
            // Never start cores behind an unidentified port holder:
            // if serve() lost the bind race, its thread errors above;
            // reaching here means something else owns the port or the
            // panel is wedged. Fail so systemd restarts us cleanly.
            stop_cores(&app, 1);
            return Err(format!(
                "面板端口 {listen} 在 10s 内未以 TsuRouter 身份响应（端口可能被其他进程占用），未启动内核"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let state: AppState = store.snapshot();
    if state.settings.auto_start_cores && !shutdown::requested() {
        if let Err(e) = app.cores.lock().unwrap().start_all(&state) {
            eprintln!("core start deferred: {e}");
        }
    }
    loop {
        if shutdown::requested() {
            eprintln!("shutdown signal received, stopping cores");
            stop_cores(&app, 0);
            return Ok(());
        }
        if server.is_finished() {
            let result = server.join()
                .unwrap_or_else(|_| Err("panel thread panicked".into()));
            stop_cores(&app, 1);
            return result;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Menu often runs as root; files it creates under the data dir must stay
/// readable by the service user (owner of the data dir). Only chown the
/// exact paths handed in — never a user-typed directory tree (typing
/// /etc as the cert dir must not re-own /etc recursively) — and never
/// follow a symlink target.
fn chown_to_data_owner(data_dir: &std::path::Path, targets: &[&std::path::Path],
                       recursive: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::metadata(data_dir) {
            for target in targets {
                if std::fs::symlink_metadata(target)
                    .map(|m| m.file_type().is_symlink()).unwrap_or(true) {
                    continue;
                }
                let mut cmd = std::process::Command::new("chown");
                if recursive { cmd.arg("-R"); }
                // A silent chown failure leaves root-owned files the
                // service user cannot read — say so instead of
                // reporting success.
                match cmd.arg(format!("{}:{}", md.uid(), md.gid()))
                    .arg(target).status() {
                    Ok(st) if st.success() => {}
                    Ok(st) => println!(
                        "警告: chown {} 失败 (exit {:?})，服务用户可能读不了该路径，请手动 chown",
                        target.display(), st.code()),
                    Err(e) => println!(
                        "警告: chown {} 失败 ({e})，服务用户可能读不了该路径，请手动 chown",
                        target.display()),
                }
            }
        } else {
            println!("警告: 读不到数据目录 {} 的属主，未做 chown", data_dir.display());
        }
    }
    #[cfg(not(unix))]
    let _ = (data_dir, targets, recursive);
}

/// True if any existing component of `path` below `base` (inclusive of
/// the final component, exclusive of base itself) is a symlink.
/// Checking only the final component misses a symlinked intermediate
/// directory redirecting root's writes outside the data dir.
fn has_symlink_below(base: &std::path::Path, path: &std::path::Path) -> bool {
    let Ok(rel) = path.strip_prefix(base) else {
        // Not under base: at least check the path itself.
        return std::fs::symlink_metadata(path)
            .map(|m| m.file_type().is_symlink()).unwrap_or(false);
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur)
            .map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return true;
        }
    }
    false
}

/// Validate a certificate DNS name / IP for openssl -subj/-addext.
/// Returns an error message (with an IDN hint for non-ASCII names).
fn validate_cert_name(name: &str) -> Result<(), String> {
    if name.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    if !name.is_ascii() {
        return Err(format!(
            "证书域名含非 ASCII 字符: {name}（国际化域名请先转成 punycode，如 xn--… 后再输入）"));
    }
    if name.is_empty() || name.len() > 253 {
        return Err(format!("证书域名不合法: {name}（总长须 1-253）"));
    }
    if name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return Err(format!("证书域名不合法: {name}（不能以 . 开头/结尾或含空标签）"));
    }
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63
            || label.starts_with('-') || label.ends_with('-')
            || !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!(
                "证书域名标签不合法: {label}（每段 1-63 位字母/数字/连字符，不能以连字符开头或结尾）"));
        }
    }
    Ok(())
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
                    // Same 313 socket-first probe as the panel.
                    let sock = store.dir.join("yamabiko")
                        .join(format!("{}.sock", ep.node_id));
                    match tsurouter::cores::probe_yamabiko_status(
                            &sock, ep.control_port,
                            std::time::Duration::from_millis(700)) {
                        Ok(v) => println!("yamabiko {} (socks 127.0.0.1:{}): 运行中 active={} version={}",
                            ep.name, ep.socks_port,
                            v.get("active").and_then(|x| x.as_str()).unwrap_or("?"),
                            v.get("version").and_then(|x| x.as_str()).unwrap_or("?")),
                        Err(e) => {
                            // Wake listener up but control down =
                            // sleeping (traffic wakes it) or starting;
                            // both down = core not running.
                            let wake_up = std::net::TcpStream::connect_timeout(
                                &std::net::SocketAddr::from(
                                    ([127, 0, 0, 1], ep.socks_port)),
                                std::time::Duration::from_millis(300)).is_ok();
                            if wake_up {
                                println!("yamabiko {} (socks 127.0.0.1:{}): 睡眠中或启动中（有流量自动唤醒）",
                                    ep.name, ep.socks_port);
                            } else {
                                println!("yamabiko {} (socks 127.0.0.1:{}): 未运行（控制面不可达: {e}）",
                                    ep.name, ep.socks_port);
                            }
                        }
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
                let home_dir = store.dir.join("concord-home");
                let ui_dir = home_dir.join("ui");
                // A symlinked concord-home or ui would redirect root's
                // writes (and the swap below) outside the data dir.
                // Check every component below the data dir, not just
                // the final one.
                if has_symlink_below(&store.dir, &ui_dir) {
                    println!("{} 路径中有符号链接, 拒绝操作, 请先手动处理", ui_dir.display());
                    continue;
                }
                if let Err(e) = std::fs::create_dir_all(&home_dir) {
                    println!("创建 {} 失败: {e}", home_dir.display());
                    continue;
                }
                // Re-check after creation (TOCTOU) and make sure the
                // intermediate dir itself belongs to the service user
                // (non-recursive: never re-own a whole tree here).
                if has_symlink_below(&store.dir, &home_dir) {
                    println!("{} 是符号链接, 拒绝操作, 请先手动处理", home_dir.display());
                    continue;
                }
                chown_to_data_owner(&store.dir, &[&home_dir], false);
                let url = "https://github.com/Zephyruso/zashboard/releases/latest/download/dist-no-fonts.zip";
                println!("下载 zashboard: {url}");
                // Private mktemp-style dir, created atomically at 0700
                // (create-then-chmod leaves a window where the dir is
                // umask-default): a fixed /tmp path would let any local
                // user pre-plant a symlink and have root's curl
                // overwrite an arbitrary file through it.
                let make_private_dir = |parent: &std::path::Path, prefix: &str|
                    -> Option<std::path::PathBuf> {
                    for _ in 0..16 {
                        let cand = parent.join(format!(
                            "{prefix}-{}-{}", std::process::id(),
                            &tsurouter::auth::random_token()[..12]));
                        let mut builder = std::fs::DirBuilder::new();
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::DirBuilderExt;
                            builder.mode(0o700);
                        }
                        if builder.create(&cand).is_ok() {
                            return Some(cand);
                        }
                    }
                    None
                };
                let Some(tmp_dir) = make_private_dir(
                    &std::env::temp_dir(), "tsurouter-zashboard") else {
                    println!("无法创建临时目录, 请检查 /tmp 后重试");
                    continue;
                };
                let zip = tmp_dir.join("dist.zip");
                let dl = std::process::Command::new("curl")
                    .args(["-fL", "--proto", "=https", "--proto-redir", "=https",
                           "--tlsv1.2", "--connect-timeout", "15",
                           "--max-time", "300", "--max-filesize", "104857600",
                           "-o"])
                    .arg(&zip).arg(url).status();
                match dl {
                    Ok(st) if st.success() => {
                        // Extract into a staging dir inside concord-home
                        // (same filesystem, so the final rename is
                        // atomic) and only swap it into place after
                        // validation — a bad archive must not destroy
                        // the working ui/ that is already installed.
                        let staging = make_private_dir(&home_dir, ".ui-staging");
                        let Some(staging) = staging else {
                            println!("无法在 {} 创建 staging 目录", home_dir.display());
                            let _ = std::fs::remove_dir_all(&tmp_dir);
                            continue;
                        };
                        // Validate every member before writing anything:
                        // no absolute/.. paths (ZipSlip), no symlinks or
                        // special files, bounded count/total size.
                        let extract = r#"
import os, sys, zipfile
zf = zipfile.ZipFile(sys.argv[1])
dest = os.path.realpath(sys.argv[2])
infos = zf.infolist()
assert len(infos) <= 10000, "too many members"
assert sum(i.file_size for i in infos) <= 200 * 1024 * 1024, "archive too large"
for i in infos:
    name = i.filename
    mode = (i.external_attr >> 16) & 0o170000
    assert mode in (0, 0o100000, 0o040000), f"special file: {name}"
    target = os.path.realpath(os.path.join(dest, name))
    assert target == dest or target.startswith(dest + os.sep), f"escapes dest: {name}"
for i in infos:
    target = os.path.join(dest, i.filename)
    if i.is_dir():
        os.makedirs(target, exist_ok=True)
    else:
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with zf.open(i) as src, open(target, "wb") as out:
            while True:
                chunk = src.read(65536)
                if not chunk: break
                out.write(chunk)
"#;
                        let un = std::process::Command::new("python3")
                            .args(["-c", extract])
                            .arg(&zip).arg(&staging).status();
                        let valid = matches!(un, Ok(st) if st.success())
                            && staging.join("index.html").exists()
                            && !has_symlink_below(&store.dir, &ui_dir);
                        if !valid {
                            println!("解压/校验失败 (压缩包成员校验未通过或 python3 不可用), 现有 ui 未动, 请重试");
                            let _ = std::fs::remove_dir_all(&staging);
                        } else {
                            chown_to_data_owner(&store.dir, &[&staging], true);
                            // Swap: ui -> .ui-old-<rand>, staging -> ui,
                            // then drop the old tree. Roll back on error.
                            let old = home_dir.join(format!(
                                ".ui-old-{}-{}", std::process::id(),
                                &tsurouter::auth::random_token()[..12]));
                            let moved_old = if ui_dir.exists() {
                                std::fs::rename(&ui_dir, &old).is_ok()
                            } else { true };
                            if moved_old
                                && std::fs::rename(&staging, &ui_dir).is_ok() {
                                if old.is_dir() {
                                    let _ = std::fs::remove_dir_all(&old);
                                } else if old.exists() {
                                    let _ = std::fs::remove_file(&old);
                                }
                                // Intermediate + final dir ownership,
                                // non-recursive (contents already chowned
                                // in staging).
                                chown_to_data_owner(&store.dir,
                                    &[&home_dir, &ui_dir], false);
                                println!("zashboard 已装到 {}", ui_dir.display());
                                println!("在你的 YAML 顶层加两行 (已有则不用):");
                                println!("  external-ui: ui");
                                println!("  external-ui-name: zashboard");
                                println!("重启服务后打开 http://<LXC-IP>:<controller端口>/ui/");
                            } else {
                                println!("换入新 ui 失败, 正在恢复原有 ui");
                                if old.exists() && !ui_dir.exists() {
                                    let _ = std::fs::rename(&old, &ui_dir);
                                }
                                let _ = std::fs::remove_dir_all(&staging);
                            }
                        }
                    }
                    _ => println!("下载失败, 请检查网络后重试 (也可手动下载 dist-no-fonts.zip 解压到 {})",
                        ui_dir.display()),
                }
                let _ = std::fs::remove_dir_all(&tmp_dir);
            }
            "9" => {
                let name = ask("证书域名或 IP (回车=随机域名): ");
                let name = if name.is_empty() {
                    let rand: String = tsurouter::auth::random_token()
                        .chars().take(12).collect();
                    format!("{rand}.example.com")
                } else { name };
                // The name lands in openssl -subj/-addext; validate
                // per DNS label (rejects commas/slashes/underscores,
                // empty or hyphen-edged labels) and hint at punycode
                // for IDN names instead of a bare "invalid".
                if let Err(e) = validate_cert_name(&name) {
                    println!("{e}");
                    continue;
                }
                println!("证书域名: {name}");
                // Concord only reads certificate files inside its home
                // directory; a path outside (e.g. /etc/concord/certs)
                // silently skips the listener.
                let home_dir = store.dir.join("concord-home");
                let default_dir = home_dir.join("certs");
                let dir = ask(&format!("证书目录 (回车={}): ", default_dir.display()));
                let using_default = dir.is_empty();
                let cert_dir = if using_default {
                    default_dir.clone()
                } else { std::path::PathBuf::from(&dir) };
                // Check every component below the data dir, not just
                // concord-home: a symlinked certs/ subdir would
                // redirect root's openssl writes (private key!) just
                // the same. For a user-typed dir outside the data dir,
                // at least refuse if the dir itself is a symlink.
                if has_symlink_below(&store.dir, &cert_dir) {
                    println!("{} 路径中有符号链接, 拒绝操作, 请先手动处理",
                        cert_dir.display());
                    continue;
                }
                let cert_dir = match std::fs::create_dir_all(&cert_dir) {
                    Ok(()) => cert_dir,
                    Err(_) => {
                        let fallback = store.dir.join("certs");
                        if has_symlink_below(&store.dir, &fallback) {
                            println!("{} 是符号链接, 拒绝操作, 请先手动处理",
                                fallback.display());
                            continue;
                        }
                        std::fs::create_dir_all(&fallback).map_err(|e| e.to_string())?;
                        println!("{} 不可写, 改存 {}", cert_dir.display(), fallback.display());
                        fallback
                    }
                };
                // Re-check after creation (TOCTOU), then chown the
                // intermediate dirs we created under the data dir —
                // non-recursively, and never a user-typed tree.
                if has_symlink_below(&store.dir, &cert_dir) {
                    println!("{} 路径中有符号链接, 拒绝操作, 请先手动处理",
                        cert_dir.display());
                    continue;
                }
                if cert_dir.starts_with(&store.dir) {
                    let mut intermediates: Vec<&std::path::Path> = Vec::new();
                    if cert_dir.starts_with(&home_dir) {
                        intermediates.push(&home_dir);
                    }
                    intermediates.push(&cert_dir);
                    chown_to_data_owner(&store.dir, &intermediates, false);
                }
                let cert = cert_dir.join("self-signed.crt");
                let key = cert_dir.join("self-signed.key");
                // openssl writes through symlinks; a pre-planted
                // self-signed.key -> /etc/... must not be followed.
                for p in [&cert, &key] {
                    if std::fs::symlink_metadata(p)
                            .map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                        let _ = std::fs::remove_file(p);
                    }
                }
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
                        // Only the two files just generated — cert_dir is
                        // user-typed and may be /etc or similar.
                        chown_to_data_owner(&store.dir, &[&cert, &key], false);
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

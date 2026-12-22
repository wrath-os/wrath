use std::path::{Path, PathBuf};

use wrath_eval::{
    ConfigFs, ConfigKind, DirFs, Evaluation, Input, MemFs, Module, OptionPath, OptionSpec, Output,
    Schema, Sources, Type, describe_outputs, evaluate, explain,
};

use super::load;

// nginx and pam-base read and write what base and ssh declare, base needs disks, kernel and
// state, and disks writes zfs's options.
const MODULES: [&str; 14] = [
    "base",
    "disks",
    "firewall",
    "fprintd",
    "kernel",
    "nginx",
    "pam",
    "pam-base",
    "ssh",
    "state",
    "syncthing",
    "system",
    "users",
    "zfs",
];

fn repo() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// A checkout of grapes, whose modules these tests run: `WRATH_GRAPES`, or one beside wrath's.
fn grapes() -> PathBuf {
    std::env::var_os("WRATH_GRAPES").map_or_else(|| repo().join("../grapes"), PathBuf::from)
}

fn base_schema() -> Schema {
    let mut schema = Schema::default();
    schema
        .declare("system.hostname", OptionSpec::new(Type::Str))
        .unwrap();
    schema
}

/// Evaluates a fixture config with the named built-in modules.
fn evaluate_fixture(config: &str, names: &[&str]) -> Evaluation {
    // Relative, so locations in snapshots don't depend on where the repository is.
    let config = DirFs::new(format!("../../fixtures/configs/{config}"));
    evaluate_with(&config, names).unwrap_or_else(|e| panic!("{e}"))
}

/// Evaluates a config with the named built-in modules, with errors rendered.
fn evaluate_with(config: &dyn ConfigFs, names: &[&str]) -> Result<Evaluation, String> {
    let mut sources = Sources::default();
    let modules: Vec<Box<dyn Module>> = names
        .iter()
        .map(|name| {
            let path = format!("modules/{name}.star");
            let text = std::fs::read_to_string(grapes().join(&path)).unwrap();
            load(&mut sources, &path, text, &grapes().join("modules"))
                .unwrap_or_else(|e| panic!("{}", wrath_eval::render(&[e], &sources)))
        })
        .collect();
    evaluate(Input {
        sources,
        config,
        kind: ConfigKind::System,
        user: None,
        role: None,
        hardware: None,
        schema: Schema::default(),
        modules: &modules,
    })
    .map_err(|e| e.to_string())
}

fn run(source: &str) -> Result<Evaluation, String> {
    let mut sources = Sources::default();
    let module = load(
        &mut sources,
        "test.star",
        source.to_owned(),
        &grapes().join("modules"),
    )
    .map_err(|e| wrath_eval::render(&[e], &sources))?;
    evaluate(Input {
        sources,
        config: &MemFs::new([("system.toml", "[system]\nhostname = \"box\"\n")]),
        kind: ConfigKind::System,
        user: None,
        role: None,
        hardware: None,
        schema: base_schema(),
        modules: &[module],
    })
    .map_err(|e| e.to_string())
}

#[test]
fn the_built_in_modules_render_the_fixture() {
    let evaluation = evaluate_fixture("s4", &MODULES);

    insta::assert_snapshot!("s4_outputs", describe_outputs(&evaluation));
    let why = |path: &str| explain(&evaluation, Some(&OptionPath::parse(path).unwrap())).unwrap();
    insta::assert_snapshot!(why("security.pam.services.sudo.auth"), @r#"
    security.pam.services.sudo.auth = [{ args = ["conffile=/etc/pam/environment", "readenv=0"], control = "required", module = "pam_env.so", name = "env" }, { control = "sufficient", module = "pam_fprintd.so", name = "fprintd" }, { args = ["likeauth", "try_first_pass"], control = "sufficient", module = "pam_unix.so", name = "unix" }]
      set by module `fprintd` at modules/fprintd.star:14:9: [{ after = "env", before = "unix", control = "sufficient", module = "pam_fprintd.so", name = "fprintd" }]
      set by module `pam-base` at modules/pam-base.star:14:9: [{ args = ["conffile=/etc/pam/environment", "readenv=0"], control = "required", module = "pam_env.so", name = "env" }, { after = "env", args = ["likeauth", "try_first_pass"], control = "sufficient", module = "pam_unix.so", name = "unix" }, { after = "unix", control = "required", module = "pam_deny.so", name = "deny" }]
      overrides [], default
      removes ["deny"], set at ../../fixtures/configs/s4/system.toml:9:8
    "#);
}

#[test]
fn settings_point_at_the_exact_call() {
    let evaluation = evaluate_fixture("s4", &MODULES);

    insta::assert_snapshot!(
        explain(&evaluation, Some(&OptionPath::parse("networking.firewall.allowed_tcp_ports").unwrap())).unwrap(),
        @"
    networking.firewall.allowed_tcp_ports = [80, 22000]
      set by module `nginx` at modules/nginx.star:108:9: [80]
      set by module `syncthing` at modules/syncthing.star:237:9: [22000]
      overrides [], default
    "
    );
}

#[test]
fn errors_point_at_the_expression() {
    insta::assert_snapshot!(run(r#"
def render(ctx: Context):
    ctx.read("system.hostnam")

module(name = "typo", options = {}, render = render)
"#).unwrap_err(), @r#"
    error: unknown option `system.hostnam`; did you mean `system.hostname`?
     --> test.star:3:5
      |
    3 |     ctx.read("system.hostnam")
      |     ^^^^^^^^^^^^^^^^^^^^^^^^^^ here
    "#);
}

#[test]
fn a_file_says_how_running_programs_read_it_again() {
    let evaluation = run(r#"
def render(ctx: Context):
    ctx.file("/etc/xdg/foot/foot.ini", "x\n", reload = "watched")
    ctx.file("~/.config/niri/config.kdl", "x\n", user = "john", reload = "watched")
    ctx.file("~/.config/mako/config", "x\n", user = "john", reload = ["makoctl", "reload"])
    ctx.file("~/.config/kitty/kitty.conf", "x\n", user = "john",
             reload = {"signal": "USR1", "program": "kitty"})
    ctx.file("~/.config/bat/config", "x\n", user = "john")

module(name = "desktop", options = {}, render = render)
"#)
    .unwrap();

    let reloads = &output_of(&evaluation, "desktop").reloads;
    let shown: Vec<String> = reloads
        .iter()
        .map(|(path, reload)| format!("{path}: {}", reload.describe()))
        .collect();
    insta::assert_snapshot!(shown.join("\n"), @"
    /etc/xdg/foot/foot.ini: read again on its own
    ~john/.config/kitty/kitty.conf: read again when kitty gets SIGUSR1
    ~john/.config/mako/config: read again with `makoctl reload`
    ~john/.config/niri/config.kdl: read again on its own
    ");
}

#[test]
fn a_reload_is_a_way_programs_read_files_again() {
    let error_of = |call: &str| {
        run(&format!(
            "def render(ctx: Context):\n    {call}\n\n\
             module(name = \"m\", options = {{}}, render = render)\n"
        ))
        .unwrap_err()
    };

    let system = error_of(r#"ctx.file("/etc/mako", "x", reload = ["makoctl", "reload"])"#);
    assert!(system.contains("runs in a user's session"), "{system}");
    let word = error_of(r#"ctx.file("~/.a", "x", user = "j", reload = "sometimes")"#);
    assert!(word.contains("`\"watched\"`"), "{word}");
    let empty = error_of(r#"ctx.file("~/.a", "x", user = "j", reload = [])"#);
    assert!(empty.contains("an empty command"), "{empty}");
    let signal = error_of(
        r#"ctx.file("~/.a", "x", user = "j", reload = {"signal": "KILL", "program": "a"})"#,
    );
    assert!(signal.contains("HUP, USR1 or USR2"), "{signal}");
    let program = error_of(r#"ctx.file("~/.a", "x", user = "j", reload = {"signal": "USR1"})"#);
    assert!(program.contains("`program`"), "{program}");
}

#[test]
fn a_file_says_which_files_of_its_programs_own_go_over_it() {
    let evaluation = run(r#"
def render(ctx: Context):
    ctx.file("~/.config/noctalia/config.toml", "x\n", user = "john",
             overridden_by = ["~/.local/state/noctalia/settings.toml"],
             hint = "`noctalia config export merged` shows it")
    ctx.file("~/.config/a", "x\n", user = "john", overridden_by = ["~/.a", "~/.b"])
    ctx.file("~/.config/bat/config", "x\n", user = "john")

module(name = "desktop", options = {}, render = render)
"#)
    .unwrap();

    let overridden = &output_of(&evaluation, "desktop").overridden;
    let shown: Vec<String> = overridden
        .iter()
        .map(|(path, over)| format!("{path}: {}", over.by.join(" ")))
        .collect();
    let hint = overridden["~john/.config/noctalia/config.toml"]
        .hint
        .as_deref();
    assert_eq!(hint, Some("`noctalia config export merged` shows it"));
    insta::assert_snapshot!(shown.join("\n"), @r#"
    ~john/.config/a: ~/.a ~/.b
    ~john/.config/noctalia/config.toml: ~/.local/state/noctalia/settings.toml
    "#);

    let error_of = |call: &str| {
        run(&format!(
            "def render(ctx: Context):\n    {call}\n\n\
             module(name = \"m\", options = {{}}, render = render)\n"
        ))
        .unwrap_err()
    };
    let system = error_of(r#"ctx.file("/etc/a", "x", overridden_by = ["~/.a"])"#);
    assert!(system.contains("for a file in a home"), "{system}");
    let outside = error_of(r#"ctx.file("~/.a", "x", user = "j", overridden_by = ["/etc/a"])"#);
    assert!(outside.contains("starts with `~/`"), "{outside}");
    let plain = error_of(r#"ctx.file("~/.a", "x", user = "j", overridden_by = ["~/x/../b"])"#);
    assert!(plain.contains("`~/b`"), "{plain}");
    let none = error_of(r#"ctx.file("~/.a", "x", user = "j", overridden_by = [])"#);
    assert!(none.contains("names no files"), "{none}");
    let hint = error_of(r#"ctx.file("~/.a", "x", user = "j", hint = "see")"#);
    assert!(hint.contains("goes with `overridden_by`"), "{hint}");
}

#[test]
fn values_read_are_copies() {
    let evaluation = run(r#"
def render(ctx: Context):
    system = ctx.read("system")
    system["hostname"] = "other"
    ctx.file("/hostname", ctx.read("system.hostname"))

module(name = "mutate", options = {}, render = render)
"#)
    .unwrap();

    assert_eq!(
        evaluation.modules()[0].output.files["/hostname"].text,
        "box"
    );
}

#[test]
fn a_module_that_runs_too_long_is_stopped() {
    let message = run(r#"
def render(ctx: Context):
    for _ in range(1000000000):
        pass

module(name = "spin", options = {}, render = render)
"#)
    .unwrap_err();

    assert!(message.contains("cancel"), "{message}");
}

#[test]
fn a_module_must_declare_itself() {
    let message = run("x = 1\n").unwrap_err();

    assert!(message.contains("never calls `module(...)`"), "{message}");
}

#[test]
fn types_and_options_are_checked() {
    let message = run(r#"
module(name = "x", options = {"a": types.list(option(types.str))}, render = None)
"#)
    .unwrap_err();

    assert!(message.contains("expected a type"), "{message}");
}

fn output_of<'a>(evaluation: &'a Evaluation, module: &str) -> &'a Output {
    &evaluation
        .modules()
        .iter()
        .find(|rendered| rendered.name == module)
        .unwrap_or_else(|| panic!("no module `{module}`"))
        .output
}

/// The files, units and triggers one module renders, as text.
fn rendered_by(evaluation: &Evaluation, module: &str) -> String {
    let output = output_of(evaluation, module);
    let mut out = String::new();
    for (path, file) in &output.files {
        out.push_str(&format!("{path}\n{}\n", file.text));
    }
    for (name, unit) in &output.units {
        out.push_str(&format!("{name}\n{}\n", unit.text()));
    }
    for ((unit, action), paths) in &output.triggers {
        out.push_str(&format!("{} {unit} on {paths:?}\n", action.as_str()));
    }
    out
}

// base reads the disks and the hardware to work out the kernel's command line.
const NETWORK_MODULES: [&str; 9] = [
    "base",
    "disks",
    "firewall",
    "kernel",
    "network",
    "state",
    "system",
    "tailscale",
    "zfs",
];

#[test]
fn networks_and_dns_render_for_networkd_and_resolved() {
    let evaluation = evaluate_fixture("network", &NETWORK_MODULES);

    insta::assert_snapshot!(rendered_by(&evaluation, "network"), @r#"
    /etc/systemd/network/10-lan.network
    [Match]
    Name=enp*
    Name=wlan*
    Name=wlp*

    [DHCPv4]
    UseHostname=no

    [Network]
    DHCP=yes
    IPv6AcceptRA=yes
    IPv6PrivacyExtensions=yes
    IgnoreCarrierLoss=3s
    LLDP=yes

    /etc/systemd/resolved.conf.d/wrath.conf
    [Resolve]
    Cache=no-negative
    DNSSEC=no
    FallbackDNS=9.9.9.9 149.112.112.112

    reload systemd-networkd.service on {"/etc/systemd/network/10-lan.network"}
    restart systemd-resolved.service on {"/etc/systemd/resolved.conf.d/wrath.conf"}
    "#);
}

#[test]
fn tailscale_runs_its_agent_and_networkd_leaves_its_interface_alone() {
    let evaluation = evaluate_fixture("network", &NETWORK_MODULES);

    insta::assert_snapshot!(rendered_by(&evaluation, "tailscale"), @r#"
    /etc/systemd/network/50-tailscale.network
    [Match]
    Name=tailscale0

    [Link]
    ActivationPolicy=manual
    Unmanaged=yes

    tailscaled.service
    [Unit]
    After=network-pre.target
    After=network-online.target
    After=systemd-resolved.service
    Description=Tailscale node agent
    Wants=network-pre.target
    Wants=network-online.target

    [Service]
    CacheDirectory=tailscale
    CacheDirectoryMode=0750
    Environment=TS_DEBUG_FIREWALL_MODE=nftables
    ExecStart=tailscaled --state=/var/lib/tailscale/tailscaled.state --socket=/run/tailscale/tailscaled.sock --port=41641 --tun tailscale0
    ExecStopPost=tailscaled --cleanup
    Restart=on-failure
    RuntimeDirectory=tailscale
    RuntimeDirectoryMode=0755
    StateDirectory=tailscale
    StateDirectoryMode=0700
    Type=notify

    [Install]
    WantedBy=multi-user.target

    reload systemd-networkd.service on {"/etc/systemd/network/50-tailscale.network"}
    "#);
    let firewall = rendered_by(&evaluation, "firewall");
    assert!(
        firewall.contains("iifname \"tailscale0\" accept"),
        "{firewall}"
    );
}

#[test]
fn ollama_runs_sandboxed_with_the_package_for_its_gpus() {
    let evaluation = evaluate_fixture(
        "ollama",
        &[
            "base", "disks", "firewall", "kernel", "ollama", "state", "system", "zfs",
        ],
    );

    insta::assert_snapshot!(rendered_by(&evaluation, "ollama"), @r#"
    ollama.service
    [Unit]
    After=network.target
    Description=Server for local large language models

    [Service]
    CapabilityBoundingSet=
    DeviceAllow=char-nvidiactl
    DeviceAllow=char-nvidia-caps
    DeviceAllow=char-nvidia-frontend
    DeviceAllow=char-nvidia-uvm
    DeviceAllow=char-drm
    DeviceAllow=char-fb
    DeviceAllow=char-kfd
    DevicePolicy=closed
    DynamicUser=yes
    Environment="HOME=/var/lib/ollama"
    Environment="OLLAMA_MODELS=/var/lib/ollama/models"
    Environment="OLLAMA_HOST=0.0.0.0:11434"
    Environment="HSA_OVERRIDE_GFX_VERSION=11.0.0"
    Environment="OLLAMA_IGPU_ENABLE=1"
    ExecStart=ollama serve
    LockPersonality=yes
    MemoryDenyWriteExecute=yes
    NoNewPrivileges=yes
    PrivateDevices=no
    PrivateTmp=yes
    PrivateUsers=yes
    ProcSubset=all
    ProtectClock=yes
    ProtectControlGroups=yes
    ProtectHome=yes
    ProtectHostname=yes
    ProtectKernelLogs=yes
    ProtectKernelModules=yes
    ProtectKernelTunables=yes
    ProtectProc=invisible
    ProtectSystem=strict
    RemoveIPC=yes
    RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
    RestrictNamespaces=yes
    RestrictRealtime=yes
    RestrictSUIDSGID=yes
    StateDirectory=ollama
    SupplementaryGroups=render
    SystemCallArchitectures=native
    SystemCallFilter=@system-service @resources
    SystemCallFilter=~@privileged
    Type=exec
    UMask=0077
    WorkingDirectory=/var/lib/ollama

    [Install]
    WantedBy=multi-user.target
    "#);
    assert_eq!(
        output_of(&evaluation, "ollama").packages,
        ["ollama-rocm".to_owned()].into()
    );
    assert!(rendered_by(&evaluation, "firewall").contains("tcp dport 11434 accept"));
}

const SECRET_MODULES: [&str; 6] = [
    "files",
    "firewall",
    "secrets",
    "syncthing",
    "system",
    "users",
];

#[test]
fn secrets_are_declared_with_their_encrypted_files_and_paths_take_them() {
    let evaluation = evaluate_fixture("secrets", &SECRET_MODULES);

    insta::assert_debug_snapshot!(output_of(&evaluation, "secrets").secrets);
    let ciphertext =
        std::fs::read(repo().join("fixtures/configs/secrets/secrets/api-token.age")).unwrap();
    let hash = blake3::hash(&ciphertext).to_hex().to_string();
    let files = evaluation.secret_files();
    assert_eq!(files.keys().collect::<Vec<_>>(), ["api-token", "sync-key"]);
    for file in files.values() {
        assert!(
            file.source.ends_with("secrets/api-token.age"),
            "{}",
            file.source
        );
        assert_eq!(file.hash, hash);
    }
    let syncthing = rendered_by(&evaluation, "syncthing");
    assert!(
        syncthing
            .contains("/run/wrath/secrets/sync-key /var/lib/syncthing/.config/syncthing/key.pem"),
        "{syncthing}"
    );
}

#[test]
fn files_with_secrets_are_filled_in_on_the_machine() {
    let evaluation = evaluate_fixture("secrets", &SECRET_MODULES);
    let templates = &output_of(&evaluation, "files").templates;

    insta::assert_debug_snapshot!(templates, @r#"
    {
        "/etc/app/env": Template {
            parts: [
                Text(
                    "TOKEN=",
                ),
                Secret(
                    "api-token",
                ),
                Text(
                    "\nMODE=prod\n",
                ),
            ],
            owner: "syncthing",
            group: None,
            mode: 256,
        },
    }
    "#);
}

#[test]
fn formats_and_plus_keep_secrets_for_the_machine_to_fill_in() {
    let module = r#"
def render(ctx: Context):
    token = ctx.read("services.app.token")
    ctx.file("/etc/app.toml", formats.toml({"token": token, "port": 80}), owner = "app")
    ctx.file("/etc/app.env", "TOKEN=" + token + "\n", 0o440, group = "app")

module(
    name = "app",
    options = {"services.app.token": option(types.str, runtime = True)},
    render = render,
)
"#;
    let mut sources = Sources::default();
    let secrets = std::fs::read_to_string(grapes().join("modules/secrets.star")).unwrap();
    let modules = vec![
        load(
            &mut sources,
            "app.star",
            module.to_owned(),
            &grapes().join("modules"),
        )
        .unwrap(),
        load(
            &mut sources,
            "modules/secrets.star",
            secrets,
            &grapes().join("modules"),
        )
        .unwrap(),
    ];
    let config = MemFs::new([
        (
            "system.toml",
            "[system]\nhostname = \"box\"\n\n[secrets.tok]\n\n\
             [services.app]\ntoken = \"${secret.tok}\"\n",
        ),
        ("secrets/tok.age", ""),
    ]);
    let evaluation = evaluate(Input {
        sources,
        config: &config,
        kind: ConfigKind::System,
        user: None,
        role: None,
        hardware: None,
        schema: base_schema(),
        modules: &modules,
    })
    .unwrap_or_else(|e| panic!("{e}"));

    insta::assert_debug_snapshot!(output_of(&evaluation, "app").templates, @r#"
    {
        "/etc/app.env": Template {
            parts: [
                Text(
                    "TOKEN=",
                ),
                Secret(
                    "tok",
                ),
                Text(
                    "\n",
                ),
            ],
            owner: "root",
            group: Some(
                "app",
            ),
            mode: 288,
        },
        "/etc/app.toml": Template {
            parts: [
                Text(
                    "port = 80\ntoken = \"",
                ),
                QuotedSecret(
                    "tok",
                ),
                Text(
                    "\"\n",
                ),
            ],
            owner: "app",
            group: None,
            mode: 256,
        },
    }
    "#);
}

#[test]
fn only_files_with_secrets_have_an_owner() {
    let error = run(r#"
def render(ctx: Context):
    ctx.file("/etc/plain", "x\n", owner = "app")

module(name = "plain", options = {}, render = render)
"#)
    .unwrap_err();

    assert!(
        error.contains("only a file with secrets in it has an owner"),
        "{error}"
    );
}

#[test]
fn a_secret_must_be_declared_and_its_file_readable() {
    let config = |reference: &str| {
        let system = format!(
            "[system]\nhostname = \"box\"\n\n[secrets.api-token]\n\n[services.syncthing.main]\n\
             key = {{ secret = \"{reference}\" }}\n"
        );
        MemFs::new([("system.toml", system.as_str())])
    };

    insta::assert_snapshot!(evaluate_with(&config("api-tokn"), &SECRET_MODULES).unwrap_err(), @r#"
    error: there is no secret `api-tokn`
     --> system.toml:7:7
      |
    7 | key = { secret = "api-tokn" }
      |       ^^^^^^^^^^^^^^^^^^^^^^^ `services.syncthing.main.key` refers to it
      = help: did you mean `api-token`?
    "#);
    insta::assert_snapshot!(evaluate_with(&config("api-token"), &SECRET_MODULES).unwrap_err(), @"
    error: cannot read secret `api-token` from secrets/api-token.age: entity not found
     = help: create it with `wrath secret edit api-token`, or set its `file`
    ");
}

/// The files and packages one module puts in users' homes, as text.
fn homes_of(evaluation: &Evaluation, module: &str) -> String {
    let mut out = String::new();
    for (user, home) in &output_of(evaluation, module).homes {
        for (path, file) in &home.files {
            out.push_str(&format!("{user} {path}\n{}\n", file.text));
        }
        for (name, unit) in &home.units {
            out.push_str(&format!("{user} unit {name}\n{}\n", unit.text()));
        }
        for (path, template) in &home.templates {
            let owner = format!(
                "{}:{:?} {:o}",
                template.owner, template.group, template.mode
            );
            out.push_str(&format!(
                "{user} {path} with secrets for {owner}\n{:?}\n",
                template.parts
            ));
        }
        for package in &home.packages {
            out.push_str(&format!("{user} package {package}\n"));
        }
    }
    out
}

const HOME_MODULES: [&str; 9] = [
    "files",
    "git",
    "identity",
    "jujutsu",
    "secrets",
    "session",
    "system",
    "user-services",
    "users",
];

#[test]
fn users_run_their_own_services() {
    let evaluation = evaluate_fixture("home", &HOME_MODULES);

    insta::assert_snapshot!(homes_of(&evaluation, "user-services"), @r#"
    john unit manual.service
    [Unit]
    Description=manual

    [Service]
    ExecStart=sleep infinity
    Restart=on-failure

    john unit notes-sync.service
    [Unit]
    After=network-online.target
    Description=Sync notes

    [Service]
    Environment="NOTES_DIR=/srv/my notes"
    ExecStart=notes sync --watch
    Nice=10
    Restart=on-failure

    [Install]
    WantedBy=default.target
    "#);
    let users = &output_of(&evaluation, "users").base["users"];
    assert!(users.to_string().contains("linger = true"), "{users}");
}

#[test]
fn environment_reaches_systemd_and_login_shells() {
    let evaluation = evaluate_fixture("home", &HOME_MODULES);

    insta::assert_snapshot!(homes_of(&evaluation, "session"), @r#"
    john ~/.config/environment.d/60-wrath.conf
    EDITOR=hx
    GREETING=it's "quoted"
    PATH=$HOME/bin:${PATH}

    john ~/.config/wrath/session.sh
    export EDITOR="hx"
    export GREETING="it's \"quoted\""
    export PATH="$HOME/bin:${PATH}"
    "#);
    assert_eq!(
        output_of(&evaluation, "session").next_login,
        [
            "~john/.config/wrath/session.sh".to_owned(),
            "~john/.config/environment.d/60-wrath.conf".to_owned(),
        ]
        .into(),
    );
}

#[test]
fn environment_variables_cannot_run_commands() {
    let config = MemFs::new([
        ("system.toml", "[system]\nhostname = \"box\"\n"),
        ("users/john.toml", "environment.X = \"$(id)\"\n"),
    ]);

    let error = evaluate_with(&config, &HOME_MODULES).unwrap_err();
    assert!(error.contains("users.john.environment.X"), "{error}");
}

#[test]
fn users_configure_git_and_files_in_their_homes() {
    let evaluation = evaluate_fixture("home", &HOME_MODULES);

    insta::assert_snapshot!(homes_of(&evaluation, "git"), @r#"
    john ~/.config/git/attributes
    * merge=mergiraf

    john ~/.config/git/config
    [commit]
    	gpgSign = true
    [core]
    	pager = delta
    [filter "lfs"]
    	clean = git-lfs clean -- %f
    	process = git-lfs filter-process
    	required = true
    	smudge = git-lfs smudge -- %f
    [gpg]
    	format = ssh
    [init]
    	defaultBranch = main
    [interactive]
    	diffFilter = delta --color-only
    [merge "mergiraf"]
    	driver = mergiraf merge --git %O %A %B -s %S
    	name = mergiraf
    [tag]
    	gpgSign = true
    [url "https://github.com/"]
    	insteadOf = gh:
    [user]
    	email = john@example.com
    	name = John
    	signingKey = /run/wrath/secrets/git-signing
    [includeIf "gitdir:~/work/"]
    	path = ~/.config/git/include-1

    john ~/.config/git/ignore
    *~
    .direnv*

    john ~/.config/git/include-1
    [user]
    	email = john@work.example

    john package delta
    john package git
    john package git-lfs
    "#);
    insta::assert_snapshot!(homes_of(&evaluation, "jujutsu"), @r#"
    john ~/.config/jj/config.toml
    [signing]
    backend = "ssh"
    behavior = "own"
    key = "/run/wrath/secrets/git-signing"

    [ui]
    diff-formatter = ["difft", "--color=always", "$left", "$right"]
    editor = "hx"

    [user]
    email = "john@example.com"
    name = "John"

    john package jujutsu
    "#);
    insta::assert_snapshot!(homes_of(&evaluation, "files"), @r#"
    john ~/.config/helix/config.toml
    theme = "onedark"

    john ~/.netrc with secrets for john:None 400
    [Text("machine example.com password "), Secret("git-signing"), Text("\n")]
    "#);
}

#[test]
fn home_files_start_with_a_tilde() {
    let config = MemFs::new([
        ("system.toml", "[system]\nhostname = \"box\"\n"),
        ("users/john.toml", "[files.\".bashrc\"]\ntext = \"\"\n"),
    ]);

    insta::assert_snapshot!(evaluate_with(&config, &HOME_MODULES).unwrap_err(), @r#"
    error: `.bashrc` doesn't start with `~/`
     --> users/john.toml:2:8
      |
    2 | text = ""
      |        ^^ `users.john.files.".bashrc"` is set here
      = reported by modules/files.star
    "#);
}

/// Loads `module` with `files` in a temporary modules directory it can `load` from.
fn load_from(files: &[(&str, &str)], module: &str) -> Result<Evaluation, String> {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut sources = Sources::default();
    let module = load(&mut sources, "app.star", module.to_owned(), dir.path())
        .map_err(|e| wrath_eval::render(&[e], &sources))?;
    evaluate(Input {
        sources,
        config: &MemFs::new([("system.toml", "[system]\nhostname = \"box\"\n")]),
        kind: ConfigKind::System,
        user: None,
        role: None,
        hardware: None,
        schema: base_schema(),
        modules: &[module],
    })
    .map_err(|e| e.to_string())
}

const LOADS_MERGE: &str = r#"
load("lib/merge.star", "merge")

def render(ctx: Context):
    ctx.file("/etc/merged", str(merge({"a": {"b": 1}}, {"a": {"c": 2}})) + "\n")

module(name = "app", options = {}, render = render)
"#;

#[test]
fn modules_load_helpers_from_libraries() {
    let files = [
        (
            "lib/merge.star",
            "load(\"lib/deep.star\", \"deep\")\n\ndef merge(a, b):\n    return deep(a, b)\n",
        ),
        (
            "lib/deep.star",
            "def deep(a, b):\n    out = dict(a)\n    for k, v in b.items():\n        \
             out[k] = deep(out[k], v) if type(v) == \"dict\" and k in out else v\n    return out\n",
        ),
    ];

    let evaluation = load_from(&files, LOADS_MERGE).unwrap();

    let file = &output_of(&evaluation, "app").files["/etc/merged"];
    assert_eq!(file.text, "{\"a\": {\"b\": 1, \"c\": 2}}\n");
}

/// Loads `module` as `app.star` beside `files`, and returns what it writes.
fn writes_of(files: &[(&str, &str)], module: &str) -> Result<Vec<String>, String> {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut sources = Sources::default();
    let module = load(&mut sources, "app.star", module.to_owned(), dir.path())
        .map_err(|e| wrath_eval::render(&[e], &sources))?;
    Ok(module.writes().iter().map(ToString::to_string).collect())
}

#[test]
fn modules_that_each_need_the_other_first_are_refused_even_when_off() {
    let module = |name: &str, reads: &str, writes: &str| {
        format!(
            "def render(ctx: Context) -> None:\n    \
             if ctx.read(\"{name}.enable\") and ctx.read(\"{reads}\"):\n        \
             ctx.set(\"{writes}\", True)\n\n\
             module(name = \"{name}\", options = {{\"{name}.enable\": types.bool, \
             \"{name}.flag\": types.bool}}, render = render)\n"
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let mut sources = Sources::default();
    let modules: Vec<_> = [
        module("a", "b.flag", "a.flag"),
        module("b", "a.flag", "b.flag"),
    ]
    .into_iter()
    .enumerate()
    .map(|(n, text)| load(&mut sources, &format!("m{n}.star"), text, dir.path()).unwrap())
    .collect();
    let config = "[system]\nhostname = \"box\"\n[a]\nenable = false\n[b]\nenable = false\n";

    let error = evaluate(Input {
        sources,
        config: &MemFs::new([("system.toml", config)]),
        kind: ConfigKind::System,
        user: None,
        role: None,
        hardware: None,
        schema: base_schema(),
        modules: &modules,
    })
    .unwrap_err()
    .to_string();

    assert!(
        error.contains("modules `a`, `b` each need another to have run first"),
        "{error}"
    );
    assert!(
        error.contains("`a` reads `b.flag`, which `b` writes"),
        "{error}"
    );
    assert!(
        error.contains("`b` reads `a.flag`, which `a` writes"),
        "{error}"
    );
}

#[test]
fn a_field_a_record_doesnt_have_is_refused_even_when_off() {
    let module = r#"
def render(ctx: Context) -> None:
    app = ctx.read("services.app")
    if app["enable"]:
        ctx.set("services.app.port", app["prot"])
    ctx.read("services.app")["sites"]["any"]["root"]
    ctx.read("services.app").get("extra", {})["anything"]

module(
    name = "app",
    options = {"services.app": types.record(
        enable = option(types.bool, default = False),
        port = option(types.port, default = 80),
        sites = option(types.map(option(types.str))),
        extra = option(types.freeform, optional = True),
    )},
    render = render,
)
"#;
    let dir = tempfile::tempdir().unwrap();
    let mut sources = Sources::default();
    let modules = vec![load(&mut sources, "app.star", module.to_owned(), dir.path()).unwrap()];

    let error = evaluate(Input {
        sources,
        config: &MemFs::new([("system.toml", "[system]\nhostname = \"box\"\n")]),
        kind: ConfigKind::System,
        user: None,
        role: None,
        hardware: None,
        schema: base_schema(),
        modules: &modules,
    })
    .unwrap_err()
    .to_string();

    assert!(
        error.contains("module `app` reads `prot` from `services.app`, which has no such field"),
        "{error}"
    );
    assert!(error.contains("did you mean `port`?"), "{error}");
    assert_eq!(error.matches("no such field").count(), 1, "{error}");
}

#[test]
fn what_a_module_writes_comes_from_its_code_and_its_libraries() {
    let open = "def open(ctx: Context, port: int) -> None:\n    \
                ctx.set(\"networking.firewall.allowed_tcp_ports\", [port])\n";
    let module = r#"
load("lib/firewall.star", "open")

def render(ctx: Context) -> None:
    open(ctx, 22)
    for service in ["login", "sudo"]:
        ctx.set("security.pam.services.%s.auth" % service, [])

module(name = "app", options = {}, render = render)
"#;

    let writes = writes_of(&[("lib/firewall.star", open)], module).unwrap();

    assert_eq!(
        writes,
        [
            "networking.firewall.allowed_tcp_ports",
            "security.pam.services"
        ]
    );
}

#[test]
fn a_module_that_writes_somewhere_it_cant_say_is_refused() {
    let computed = "def render(ctx: Context) -> None:\n    ctx.set(ctx.read(\"x\"), 1)\n\n\
                    module(name = \"app\", options = {}, render = render)\n";
    let error = writes_of(&[], computed).unwrap_err();
    assert!(error.contains("app.star:2"), "{error}");
    assert!(error.contains("starts computed"), "{error}");

    let library = "def f(ctx: Context) -> None:\n    ctx.set(name(), 1)\n";
    let module = "load(\"lib/f.star\", \"f\")\n\ndef render(ctx: Context) -> None:\n    f(ctx)\n\n\
                  module(name = \"app\", options = {}, render = render)\n";
    let error = writes_of(&[("lib/f.star", library)], module).unwrap_err();
    assert!(error.contains("lib/f.star:2"), "{error}");
}

#[test]
fn libraries_hold_helpers_only_and_stay_in_the_modules_directory() {
    let calls_module = "module(name = \"lib\", options = {}, render = None)\n";
    let error = load_from(&[("lib/merge.star", calls_module)], LOADS_MERGE).unwrap_err();
    assert!(
        error.contains("only a module calls `module(...)`"),
        "{error}"
    );

    let error = load_from(&[], LOADS_MERGE).unwrap_err();
    assert!(error.contains("cannot load `lib/merge.star`"), "{error}");

    let outside = LOADS_MERGE.replace("lib/merge.star", "../merge.star");
    let error = load_from(&[], &outside).unwrap_err();
    assert!(error.contains("`../merge.star` isn't a library"), "{error}");

    let cycle = [("lib/merge.star", "load(\"lib/merge.star\", \"merge\")\n")];
    let error = load_from(&cycle, LOADS_MERGE).unwrap_err();
    assert!(error.contains("loads itself"), "{error}");
}

#[test]
fn an_error_about_an_option_the_configuration_doesnt_set_points_at_the_module() {
    let error = run(r#"
def render(ctx: Context):
    ctx.error("system.timezone", "pick a timezone")

module(name = "picky", options = {}, render = render)
"#)
    .unwrap_err();

    insta::assert_snapshot!(error, @r#"
    error: pick a timezone
     --> test.star:3:5
      |
    3 |     ctx.error("system.timezone", "pick a timezone")
      |     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ here
    "#);
}

#[test]
fn a_warning_points_at_the_option_and_the_render_carries_on() {
    let evaluation = run(r#"
def render(ctx: Context):
    ctx.warn("system.hostname", "a name anyone could guess")
    ctx.file("/etc/after", "written")

module(name = "wary", options = {}, render = render)
"#)
    .unwrap();

    assert!(
        output_of(&evaluation, "wary")
            .files
            .contains_key("/etc/after")
    );
    insta::assert_snapshot!(evaluation.warnings(), @r#"
    warning: a name anyone could guess
     --> system.toml:2:12
      |
    2 | hostname = "box"
      |            ^^^^^ `system.hostname` is set here
      = reported by test.star
    "#);
}

#[test]
fn a_module_says_which_configurations_it_belongs_to() {
    let module = |configurations: &str| {
        format!(
            "module(name = \"m\", options = {{}}, render = lambda ctx: None, \
             configurations = {configurations})"
        )
    };
    let load_one = |source: String| {
        let mut sources = Sources::default();
        load(&mut sources, "m.star", source, &grapes().join("modules"))
            .map(|module| module.configurations().to_vec())
            .map_err(|e| wrath_eval::render(&[e], &sources))
    };

    assert_eq!(
        load_one(module("[\"system\", \"project\"]")),
        Ok(vec![ConfigKind::System, ConfigKind::Project])
    );
    let error = load_one(module("[\"laptop\"]")).unwrap_err();
    assert!(error.contains("not `laptop`"), "{error}");
}

#[test]
fn services_wait_for_what_they_need_and_for_being_ready() {
    let config = MemFs::new([
        ("system.toml", ""),
        (
            "users/john.toml",
            "[services.db]\ncommand = [\"postgres\", \"-D\", \"/srv/my db\"]\nready = \"tcp:5432\"\n\
             restart = \"always\"\n\n\
             [services.migrate]\ncommand = [\"migrate\", \"--to\", \"$LATEST\"]\nready = \"exit\"\n\
             needs = [\"db\"]\nautostart = false\n",
        ),
    ]);
    let evaluation = evaluate_with(&config, &["users", "user-services"]).unwrap();

    insta::assert_snapshot!(homes_of(&evaluation, "user-services"), @r#"
    john unit db.service
    [Unit]
    Description=db

    [Service]
    ExecStart=postgres -D "/srv/my db"
    ExecStartPost=bash -c 'until (exec 3<>/dev/tcp/127.0.0.1/5432) 2>/dev/null; do sleep 0.2; done'
    Restart=always

    [Install]
    WantedBy=default.target

    john unit migrate.service
    [Unit]
    After=db.service
    Description=migrate
    Requires=db.service

    [Service]
    ExecStart=migrate --to "$$LATEST"
    RemainAfterExit=yes
    Type=oneshot
    "#);
}

#[test]
fn services_say_what_they_need_and_how_they_are_ready() {
    let config = MemFs::new([
        ("system.toml", ""),
        (
            "users/john.toml",
            "[services.app]\ncommand = [\"app\"]\nready = \"tcp:http\"\nneeds = [\"dbb\"]\n",
        ),
    ]);
    let error = evaluate_with(&config, &["users", "user-services"]).unwrap_err();
    insta::assert_snapshot!(error, @r#"
    error: `ready` is `started`, `exit` or `tcp:PORT`, not `tcp:http`
     --> users/john.toml:3:9
      |
    3 | ready = "tcp:http"
      |         ^^^^^^^^^^ `users.john.services.app.ready` is set here
      = reported by modules/user-services.star
    "#);
}

/// The storage layout the `disks` module renders for `system`, as JSON.
fn storage_of(system: &str) -> Result<String, String> {
    let config = MemFs::new([("system.toml", system)]);
    let evaluation = evaluate_with(&config, &["disks", "kernel", "zfs"])?;
    let storage = &output_of(&evaluation, "disks").base["storage"];
    Ok(wrath_eval::formats::json(storage).unwrap())
}

#[test]
fn disks_are_laid_out_and_mounted_by_name() {
    let raid = storage_of(
        "[disks.nvme]\ndevices = { count = 2, kind = \"nvme\", at_least = \"500G\" }\n\
         partitions.esp = { size = \"1G\", format = \"vfat\", mount = \"/boot\", on = \"first\" }\n\
         partitions.system = { size = \"rest\", encrypt = true }\n\n\
         [filesystems.root]\nraid = \"raid1\"\non = [\"nvme.system\"]\n\
         subvolumes.\"@root\" = { mount = \"/\" }\n\
         subvolumes.\"@data\" = { mount = \"/data\", options = [\"noatime\"] }\n\
         subvolumes.\"@persist\" = {}\n",
    )
    .unwrap();
    insta::assert_snapshot!(raid, @r#"
    {
      "disks": {
        "nvme": {
          "at_least": "500G",
          "count": 2,
          "kind": "nvme",
          "paths": []
        }
      },
      "mounts": [
        {
          "device": "/dev/mapper/nvme0-system",
          "format": "btrfs",
          "options": [
            "subvol=@root",
            "degraded"
          ],
          "path": "/"
        },
        {
          "device": "/dev/disk/by-partlabel/nvme0-esp",
          "format": "vfat",
          "options": [
            "umask=0077"
          ],
          "path": "/boot"
        },
        {
          "device": "/dev/mapper/nvme0-system",
          "format": "btrfs",
          "options": [
            "subvol=@data",
            "noatime",
            "degraded"
          ],
          "path": "/data"
        }
      ],
      "partitions": [
        {
          "base": false,
          "device": 0,
          "disk": "nvme",
          "encrypt": false,
          "format": "vfat",
          "label": "nvme0-esp",
          "size": "1G"
        },
        {
          "base": false,
          "device": 0,
          "disk": "nvme",
          "encrypt": true,
          "format": "",
          "label": "nvme0-system",
          "size": "rest"
        },
        {
          "base": false,
          "device": 1,
          "disk": "nvme",
          "encrypt": true,
          "format": "",
          "label": "nvme1-system",
          "size": "rest"
        }
      ],
      "spanning": [
        {
          "degraded": "boot",
          "format": "btrfs",
          "members": [
            "/dev/mapper/nvme0-system",
            "/dev/mapper/nvme1-system"
          ],
          "name": "root",
          "raid": "raid1",
          "subvolumes": [
            "@data",
            "@persist",
            "@root"
          ]
        }
      ],
      "state": "",
      "unlock": {
        "fido2": false,
        "pcrs": [
          7
        ],
        "pin": false,
        "recovery": {
          "command": [],
          "keep": "esp"
        },
        "ssh": {
          "authorized_keys": [],
          "port": 2222
        },
        "tpm2": false
      }
    }
    "#);

    let laptop = storage_of(
        "[disks.main]\ndevices.paths = [\"/dev/disk/by-id/nvme-laptop\"]\n\
         partitions.esp = { size = \"512M\", format = \"vfat\", mount = \"/boot\" }\n\
         partitions.swap = { size = \"16G\", format = \"swap\", encrypt = true }\n\
         partitions.system = { size = \"rest\", format = \"ext4\", mount = \"/\", encrypt = true }\n",
    )
    .unwrap();
    insta::assert_snapshot!(laptop, @r#"
    {
      "disks": {
        "main": {
          "at_least": "",
          "count": 1,
          "kind": "any",
          "paths": [
            "/dev/disk/by-id/nvme-laptop"
          ]
        }
      },
      "mounts": [
        {
          "device": "/dev/mapper/main0-swap",
          "format": "swap",
          "options": [],
          "path": ""
        },
        {
          "device": "/dev/mapper/main0-system",
          "format": "ext4",
          "options": [],
          "path": "/"
        },
        {
          "device": "/dev/disk/by-partlabel/main0-esp",
          "format": "vfat",
          "options": [
            "umask=0077"
          ],
          "path": "/boot"
        }
      ],
      "partitions": [
        {
          "base": false,
          "device": 0,
          "disk": "main",
          "encrypt": false,
          "format": "vfat",
          "label": "main0-esp",
          "size": "512M"
        },
        {
          "base": false,
          "device": 0,
          "disk": "main",
          "encrypt": true,
          "format": "swap",
          "label": "main0-swap",
          "size": "16G"
        },
        {
          "base": false,
          "device": 0,
          "disk": "main",
          "encrypt": true,
          "format": "ext4",
          "label": "main0-system",
          "size": "rest"
        }
      ],
      "spanning": [],
      "state": "",
      "unlock": {
        "fido2": false,
        "pcrs": [
          7
        ],
        "pin": false,
        "recovery": {
          "command": [],
          "keep": "esp"
        },
        "ssh": {
          "authorized_keys": [],
          "port": 2222
        },
        "tpm2": false
      }
    }
    "#);
}

#[test]
fn a_raid_that_stops_without_a_disk_waits_for_all_of_them() {
    let stop = storage_of(
        "[disks.d]\ndevices.count = 2\npartitions.esp = { size = \"1G\", format = \"vfat\", \
         mount = \"/boot\", on = \"first\" }\npartitions.s = { size = \"rest\" }\n\n\
         [filesystems.root]\nraid = \"raid1\"\ndegraded = \"stop\"\non = [\"d.s\"]\nmount = \"/\"\n",
    )
    .unwrap();
    assert!(
        stop.contains("\"device=/dev/disk/by-partlabel/d1-s\""),
        "{stop}"
    );
    assert!(stop.contains("\"degraded\": \"stop\""), "{stop}");
    assert!(!stop.contains("\"degraded\"\n"), "{stop}");
}

#[test]
fn disks_say_what_doesnt_fit() {
    let errors: Vec<String> = [
        "[disks.a]\npartitions.x = { size = \"rest\", format = \"ext4\", mount = \"/\" }\n\
         partitions.y = { size = \"rest\" }\n",
        "[disks.a]\npartitions.x = { size = \"10 gigs\", format = \"ext4\", mount = \"/\" }\n",
        "[disks.a]\npartitions.x = { size = \"rest\", format = \"ext4\" }\n",
        "[disks.a]\npartitions.x = { size = \"rest\" }\n\n[filesystems.root]\non = [\"a.y\"]\n\
         mount = \"/\"\n",
        "[disks.a]\npartitions.x = { size = \"rest\" }\n\n[filesystems.root]\nraid = \"raid1\"\n\
         on = [\"a.x\"]\nmount = \"/\"\n",
        "[disks.a]\npartitions.x = { size = \"1G\", format = \"ext4\", mount = \"/srv\" }\n",
    ]
    .iter()
    .map(|system| storage_of(system).unwrap_err())
    .map(|error| error.lines().next().unwrap_or_default().to_owned())
    .collect();
    insta::assert_snapshot!(errors.join("\n"), @"
    error: only one partition can take the `rest`
    error: a size is like `1G`, or `rest`
    error: a partition with a filesystem needs a mount, and one with a mount needs its filesystem
    error: there's no partition `a.y`; partitions are named as `<disk>.<partition>`
    error: raid1 needs at least two partitions
    error: nothing is mounted at `/`
    ");
}

#[test]
fn base_modules_add_service_packages_enable_their_units_and_make_wrappers() {
    let evaluation = run(r#"
def render(ctx: Context):
    ctx.service_package("dbus")
    ctx.enable("systemd-networkd.service")
    ctx.enable("pipewire.service", user = True, wanted_by = "default.target")
    ctx.wrapper("sudo", source = "/run/current-system/sw/bin/sudo")
    ctx.wrapper("ping", source = "/run/current-system/sw/bin/ping", group = "net", mode = 0o755)

module(name = "base-test", options = {}, render = render)
"#)
    .unwrap();
    let output = output_of(&evaluation, "base-test");
    assert!(output.service_packages.contains("dbus") && output.packages.contains("dbus"));
    assert!(output.enabled["systemd-networkd.service"].is_empty());
    assert_eq!(
        output.enabled_user["pipewire.service"],
        ["default.target".to_owned()].into()
    );
    let sudo = &output.wrappers["sudo"];
    assert_eq!(
        (sudo.owner.as_str(), sudo.group.as_str(), sudo.mode),
        ("root", "root", 0o4755)
    );
    assert_eq!(output.wrappers["ping"].mode, 0o755);

    let message = run(r#"
def render(ctx: Context):
    ctx.wrapper("bin/sudo", source = "sudo")

module(name = "bad", options = {}, render = render)
"#)
    .unwrap_err();
    assert!(message.contains("absolute path"), "{message}");
}

const UNIT_MODULES: [&str; 1] = ["units"];

fn with_units(toml: &str) -> MemFs {
    MemFs::new([("system.toml", toml)])
}

#[test]
fn units_are_written_in_toml_and_timers_start_on_their_own() {
    let config = with_units(
        r#"
[units."backup.service"]
Unit.Description = "Nightly backup"
Service = { Type = "oneshot", ExecStart = "restic backup /home" }

[units."backup.timer"]
Timer.OnCalendar = "daily"

[units."manual.timer"]
Timer.OnCalendar = "weekly"
Install.WantedBy = "custom.target"

[units."nginx.service.d/limits.conf"]
Service.LimitNOFILE = 4096
"#,
    );

    let evaluation = evaluate_with(&config, &UNIT_MODULES).unwrap();
    insta::assert_snapshot!(rendered_by(&evaluation, "units"), @"
    backup.service
    [Unit]
    Description=Nightly backup

    [Service]
    ExecStart=restic backup /home
    Type=oneshot

    backup.timer
    [Timer]
    OnCalendar=daily

    [Install]
    WantedBy=timers.target

    manual.timer
    [Timer]
    OnCalendar=weekly

    [Install]
    WantedBy=custom.target

    nginx.service.d/limits.conf
    [Service]
    LimitNOFILE=4096
    ");
}

#[test]
fn a_unit_needs_a_name_systemd_knows_and_sections() {
    for (toml, expected) in [
        (
            "[units.backup]\nService.ExecStart = \"x\"\n",
            "`backup` isn't a unit name",
        ),
        (
            "[units.\"backup.service\"]\nExecStart = \"x\"\n",
            "`ExecStart` isn't a section",
        ),
    ] {
        let error = evaluate_with(&with_units(toml), &UNIT_MODULES).unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(error.contains("system.toml"), "{error}");
    }
}

const BUILD_MODULES: [&str; 1] = ["builds"];

#[test]
fn builds_say_what_differs_and_hold_their_patches() {
    let config = MemFs::new([
        (
            "system.toml",
            r#"
[builds.whisper-vulkan]
package = "whisper-cpp"
options.vulkanSupport = true
patches = ["patches/fix.patch"]

[builds.hello]
patches = ["patches/fix.patch"]
"#,
        ),
        ("patches/fix.patch", "--- a\n+++ b\n"),
    ]);

    let evaluation = evaluate_with(&config, &BUILD_MODULES).unwrap();
    let builds = &output_of(&evaluation, "builds").builds;
    assert_eq!(builds["whisper-vulkan"].package, "whisper-cpp");
    assert_eq!(builds["whisper-vulkan"].options.len(), 1);
    assert_eq!(builds["hello"].package, "hello");
    assert_eq!(evaluation.patches()["patches/fix.patch"], "--- a\n+++ b\n");
}

#[test]
fn a_build_needs_its_patches() {
    let config = MemFs::new([(
        "system.toml",
        "[builds.hello]\npatches = [\"gone.patch\"]\n",
    )]);

    let error = evaluate_with(&config, &BUILD_MODULES).unwrap_err();
    assert!(
        error.contains("cannot read patch `gone.patch` of build `hello`"),
        "{error}"
    );
}

#[test]
fn the_kernel_module_writes_settings_and_leaves_the_boot_to_the_backend() {
    let config = MemFs::new([(
        "system.toml",
        r#"
[kernel]
package = "linux-latest"
modules = ["kvm-amd"]
initrd_modules = ["nvme"]
blacklist = ["pcspkr"]
module_options.nbd = "nbds_max=2"
sysctl."vm.swappiness" = 133

[hardware]
firmware = ["linux-firmware"]
microcode = "amd"
"#,
    )]);

    let evaluation = evaluate_with(&config, &["kernel"]).unwrap();
    insta::assert_snapshot!(rendered_by(&evaluation, "kernel"), @r#"
    /etc/modprobe.d/wrath.conf
    blacklist pcspkr
    options nbd nbds_max=2

    /etc/modules-load.d/kernel.conf
    kvm-amd

    /etc/sysctl.d/60-kernel.conf
    vm.swappiness = 133

    restart systemd-modules-load.service on {"/etc/modules-load.d/kernel.conf"}
    restart systemd-sysctl.service on {"/etc/sysctl.d/60-kernel.conf"}
    "#);
    let base = &output_of(&evaluation, "kernel").base["kernel"];
    insta::assert_snapshot!(base.to_string(), @r#"{ firmware = ["linux-firmware"], initrd_modules = ["nvme"], microcode = { image = "amd-ucode.img", package = "microcode-amd" }, modprobe = "blacklist pcspkr\noptions nbd nbds_max=2\n", module_packages = [], package = "linux-latest" }"#);
}

#[test]
fn files_are_text_or_settings_in_a_format_and_restart_what_reads_them() {
    let config = MemFs::new([
        (
            "system.toml",
            r#"
[files."/etc/systemd/logind.conf.d/idle.conf"]
format = "systemd"
settings.Login.IdleAction = "suspend"
restart = ["systemd-logind.service"]

[users.john]
"#,
        ),
        (
            "users/john.toml",
            r#"
[files."~/.config/helix/config.toml"]
format = "toml"
settings.theme = "base16"
settings.editor.mouse = false
"#,
        ),
    ]);

    let evaluation = evaluate_with(&config, &["users", "files"]).unwrap();
    insta::assert_snapshot!(rendered_by(&evaluation, "files"), @r#"
    /etc/systemd/logind.conf.d/idle.conf
    [Login]
    IdleAction=suspend

    restart systemd-logind.service on {"/etc/systemd/logind.conf.d/idle.conf"}
    "#);
    insta::assert_snapshot!(homes_of(&evaluation, "files"), @r#"
    john ~/.config/helix/config.toml
    theme = "base16"

    [editor]
    mouse = false
    "#);
}

#[test]
fn a_file_is_text_or_settings_and_settings_have_a_format() {
    let error_of = |file: &str| {
        let toml = format!("[files.\"/etc/x\"]\n{file}\n");
        evaluate_with(
            &MemFs::new([("system.toml", toml.as_str())]),
            &["users", "files"],
        )
        .unwrap_err()
    };

    let both = error_of("text = \"a\"\nformat = \"toml\"\nsettings.a = 1");
    assert!(both.contains("not `text` and `settings`"), "{both}");
    let neither = error_of("mode = 420");
    assert!(neither.contains("needs `text`"), "{neither}");
    let no_format = error_of("settings.a = 1");
    assert!(no_format.contains("need a `format`"), "{no_format}");
}

const STATE_MODULES: [&str; 6] = ["users", "secrets", "disks", "kernel", "state", "zfs"];

fn state_error(toml: &str) -> String {
    evaluate_with(&MemFs::new([("system.toml", toml)]), &STATE_MODULES).unwrap_err()
}

const STATE_DISKS: &str = r#"
[disks.main]
partitions.esp = { size = "1G", format = "vfat", mount = "/boot" }
partitions.system = { size = "rest" }

[filesystems.root]
on = ["main.system"]
subvolumes."@cache" = { mount = "/cache" }
subvolumes."@keep" = { mount = "/keep" }
"#;

#[test]
fn a_state_path_makes_the_root_memory_and_is_mounted_early() {
    let toml = format!("{STATE_DISKS}\n[state]\npath = \"/keep\"\nroot_size = \"2G\"\n");
    let evaluation = evaluate_with(
        &MemFs::new([("system.toml", toml.as_str())]),
        &STATE_MODULES,
    )
    .unwrap();

    let storage = output_of(&evaluation, "disks").base["storage"].to_string();
    assert!(storage.contains("format = \"tmpfs\""), "{storage}");
    assert!(storage.contains("size=2G"), "{storage}");
    assert!(storage.contains("state = \"/keep\""), "{storage}");
    let state = output_of(&evaluation, "state").base["state"].to_string();
    assert!(
        state.contains("/etc/wrath") && state.contains("/var/lib/wrath"),
        "{state}"
    );
}

#[test]
fn state_has_to_be_kept_somewhere_mounted_and_stay_inside() {
    let unmounted = state_error(&format!("{STATE_DISKS}\n[state]\npath = \"/data\"\n"));
    assert!(
        unmounted.contains("nothing is mounted at `/data`"),
        "{unmounted}"
    );

    let on_disk = STATE_DISKS.replace(
        "subvolumes.\"@cache\"",
        "subvolumes.\"@r\" = { mount = \"/\" }\nsubvolumes.\"@cache\"",
    );
    let both = state_error(&format!("{on_disk}\n[state]\npath = \"/keep\"\n"));
    assert!(both.contains("erased at every boot"), "{both}");

    let nowhere = state_error("[state]\ndirectories = [\"/var/log\"]\n");
    assert!(nowhere.contains("needs a `state.path`"), "{nowhere}");

    let escapes = state_error(&format!(
        "{STATE_DISKS}\n[state]\npath = \"/keep\"\ndirectories = [\"/var/../etc\"]\n"
    ));
    assert!(escapes.contains("goes outside"), "{escapes}");
}

/// The options `source` declares, by path.
fn declared(source: &str) -> std::collections::BTreeMap<String, OptionSpec> {
    let mut sources = Sources::default();
    let module = load(
        &mut sources,
        "m.star",
        source.to_owned(),
        &grapes().join("modules"),
    )
    .unwrap_or_else(|e| panic!("{}", wrath_eval::render(&[e], &sources)));
    module
        .options()
        .into_iter()
        .map(|(path, spec)| (path.to_string(), spec))
        .collect()
}

#[test]
fn lists_sets_and_tables_are_empty_unless_a_default_says_otherwise() {
    let options = declared(
        "module(name = \"m\", options = {\
           \"a.ports\": option(types.set(types.port)),\
           \"a.args\": option(types.list(types.str)),\
           \"a.env\": option(types.map(option(types.str))),\
           \"a.given\": option(types.list(types.str), default = [\"x\"]),\
           \"a.maybe\": option(types.list(types.str), optional = True),\
           \"a.must\": option(types.list(types.str), required = True),\
           \"a.name\": option(types.str),\
         }, render = lambda ctx: None)",
    );
    let default = |path: &str| options[path].default.clone();
    assert_eq!(default("a.ports"), Some(wrath_eval::Value::List(vec![])));
    assert_eq!(default("a.args"), Some(wrath_eval::Value::List(vec![])));
    assert_eq!(
        default("a.env"),
        Some(wrath_eval::Value::Table(Default::default()))
    );
    assert_eq!(
        default("a.given"),
        Some(wrath_eval::Value::List(vec![wrath_eval::Value::Str(
            "x".into()
        )]))
    );
    assert_eq!(default("a.maybe"), None, "an optional list stays unset");
    assert_eq!(
        default("a.must"),
        None,
        "a list that has to be set has no default"
    );
    assert_eq!(default("a.name"), None, "a string still needs a value");
}

#[test]
fn lines_join_with_a_newline_after_each() {
    let evaluation = load_from(
        &[],
        "def render(ctx: Context):\n\
         \x20   ctx.file(\"/etc/a\", lines([\"one\", \"two\"]))\n\
         \x20   ctx.file(\"/etc/b\", lines([]))\n\
         module(name = \"m\", options = {}, render = render)\n",
    )
    .unwrap();
    let text = |path: &str| output_of(&evaluation, "m").files[path].text.clone();
    assert_eq!(text("/etc/a"), "one\ntwo\n");
    assert_eq!(text("/etc/b"), "");
}

/// Evaluates the module `source` against a system configuration `toml`.
fn evaluate_module(source: &str, toml: &str) -> Result<Evaluation, String> {
    let mut sources = Sources::default();
    let module = load(
        &mut sources,
        "m.star",
        source.to_owned(),
        &grapes().join("modules"),
    )
    .map_err(|e| wrath_eval::render(&[e], &sources))?;
    let config = format!("[system]\nhostname = \"box\"\n{toml}");
    evaluate(Input {
        sources,
        config: &MemFs::new([("system.toml", config.as_str())]),
        kind: ConfigKind::System,
        user: None,
        role: None,
        hardware: None,
        schema: base_schema(),
        modules: &[module],
    })
    .map_err(|e| e.to_string())
}

const SWITCHED: &str = "\
def render(ctx: Context):
    ctx.file(\"/etc/app\", \"port %d\\n\" % ctx.read(\"services.app.port\"))
module(
    name = \"app\",
    options = {\"services.app\": types.record(port = option(types.port, default = 80))},
    enable = ENABLED,
    render = render,
)
";

#[test]
fn a_module_that_can_be_turned_off_renders_only_when_it_is_on() {
    let off_by_default = SWITCHED.replace("ENABLED", "False");
    let files = |source: &str, toml: &str| {
        let evaluation = evaluate_module(source, toml).unwrap();
        output_of(&evaluation, "app")
            .files
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(
        files(&off_by_default, "").is_empty(),
        "off unless turned on"
    );
    assert_eq!(
        files(&off_by_default, "[services.app]\nenable = true\n"),
        ["/etc/app"]
    );
    let on_by_default = SWITCHED.replace("ENABLED", "True");
    assert_eq!(files(&on_by_default, ""), ["/etc/app"]);
    assert!(files(&on_by_default, "[services.app]\nenable = false\n").is_empty());

    let declared = declared(&off_by_default);
    let Type::Record(record) = &declared["services.app"].ty else {
        panic!("a record")
    };
    assert_eq!(
        record.fields["enable"].default,
        Some(wrath_eval::Value::Bool(false))
    );
}

#[test]
fn a_switch_needs_one_table_of_options_without_its_own() {
    let two = "module(name = \"m\", options = {\"a\": types.record(), \"b\": types.record()}, \
               enable = False, render = lambda ctx: None)";
    let mut sources = Sources::default();
    let error = load(
        &mut sources,
        "m.star",
        two.to_owned(),
        &grapes().join("modules"),
    )
    .map(|_| ())
    .unwrap_err();
    let text = wrath_eval::render(&[error], &sources);
    assert!(text.contains("one table of options"), "{text}");

    let own = SWITCHED.replace("ENABLED", "False").replace(
        "port = option",
        "enable = option(types.bool), port = option",
    );
    let mut sources = Sources::default();
    let error = load(&mut sources, "m.star", own, &grapes().join("modules"))
        .map(|_| ())
        .unwrap_err();
    let text = wrath_eval::render(&[error], &sources);
    assert!(text.contains("declares `enable` itself"), "{text}");
}

/// A module whose render calls `ctx` with `call`, and which is off, so nothing renders.
fn never_rendered(call: &str) -> String {
    format!(
        "def render(ctx: Context) -> None:\n    {call}\n\
         module(name = \"app\", enable = False, render = render,\n\
         options = {{\"services.app\": types.record(port = option(types.port, default = 80))}})\n"
    )
}

#[test]
fn a_misspelt_ctx_call_is_an_error_before_anything_renders() {
    let error = evaluate_module(&never_rendered("ctx.packge(\"jq\")"), "").unwrap_err();
    assert!(error.contains("packge"), "{error}");
}

#[test]
fn a_ctx_call_with_the_wrong_type_is_an_error_before_anything_renders() {
    let error = evaluate_module(&never_rendered("ctx.package(1)"), "").unwrap_err();
    assert!(error.contains("int"), "{error}");
}

#[test]
fn an_annotated_render_that_is_called_right_renders() {
    let source = "def render(ctx: Context) -> None:\n    ctx.package(\"jq\")\n\
                  module(name = \"m\", options = {}, render = render)\n";
    let evaluation = evaluate_module(source, "").unwrap();
    assert!(
        output_of(&evaluation, "m")
            .packages
            .iter()
            .any(|p| p == "jq")
    );
}

/// Every `.star` file under `dir`, recursively.
fn star_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            star_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "star") {
            out.push(path);
        }
    }
}

/// `file:line: name` for each `def` under `stmt` with a parameter or return type unannotated.
fn unannotated(
    module: &starlark::syntax::AstModule,
    file: &str,
    stmt: &starlark::syntax::ast::AstStmt,
    out: &mut Vec<String>,
) {
    use starlark::syntax::ast::{ParameterP, StmtP};
    if let StmtP::Def(def) = &stmt.node {
        let missing: Vec<&str> = def
            .params
            .iter()
            .filter_map(|param| match &param.node {
                ParameterP::Normal(ident, None, _)
                | ParameterP::Args(ident, None)
                | ParameterP::KwArgs(ident, None) => Some(ident.node.ident.as_str()),
                _ => None,
            })
            .chain(def.return_type.is_none().then_some("the return type"))
            .collect();
        if !missing.is_empty() {
            let line = module.file_span(stmt.span).resolve_span().begin.line + 1;
            let name = &def.name.node.ident;
            out.push(format!(
                "{file}:{line}: `{name}` lacks {}",
                missing.join(", ")
            ));
        }
    }
    stmt.visit_stmt(|child| unannotated(module, file, child, out));
}

#[test]
fn every_function_in_the_built_in_modules_is_fully_annotated() {
    let mut files = Vec::new();
    star_files(&grapes().join("modules"), &mut files);
    files.sort();
    let mut missing = Vec::new();
    for path in &files {
        let file = path.strip_prefix(grapes()).unwrap().display().to_string();
        let module = super::parse(&file, &std::fs::read_to_string(path).unwrap())
            .unwrap_or_else(|e| panic!("{e}"));
        unannotated(&module, &file, module.statement(), &mut missing);
    }
    assert!(files.len() > 40, "found only {} module files", files.len());
    assert!(missing.is_empty(), "unannotated:\n{}", missing.join("\n"));
}

#[test]
fn files_are_named_plainly_and_unit_values_stay_on_one_line() {
    let rendering = |call: &str| {
        run(&format!(
            "def render(ctx: Context):\n    {call}\n\nmodule(name = \"t\", options = {{}}, \
             render = render)\n"
        ))
    };
    let error = rendering(r#"ctx.file("/etc//sudoers", "x")"#).unwrap_err();
    assert!(error.contains("write it as `/etc/sudoers`"), "{error}");
    let error = rendering(r#"ctx.file("/etc/x/../shadow", "x")"#).unwrap_err();
    assert!(error.contains("write it as `/etc/shadow`"), "{error}");
    let error = rendering(r#"ctx.file("etc/motd", "x")"#).unwrap_err();
    assert!(error.contains("starts with `/`"), "{error}");
    let error = rendering(r#"ctx.unit("a.service", {"Service": {"Description": "a\nUser=root"}})"#)
        .unwrap_err();
    assert!(
        error.contains("`Service.Description` has a line break"),
        "{error}"
    );
    assert!(rendering(r#"ctx.file("/etc/motd", "x")"#).is_ok());
}

#[test]
fn a_module_says_how_its_secrets_are_made() {
    let module = |render: &str| {
        format!(
            "def render(ctx: Context):\n    {render}\n\n\
             module(name = \"app\", options = {{}}, render = render)\n"
        )
    };
    let script = ("make.sh", "#!/bin/sh\necho x > token\n");
    let generate = r#"ctx.generate(["token"], run = "make.sh", uses = ["jq"], input = {"n": 1})"#;
    let evaluation = load_from(&[script], &module(generate)).unwrap();
    let generator = &output_of(&evaluation, "app").generators[0];
    assert_eq!(generator.secrets, ["token".to_owned()].into());
    assert_eq!(generator.uses, ["jq".to_owned()].into());
    assert_eq!(generator.input.to_string(), "{ n = 1 }");

    let unmade = format!("{generate}\n    ctx.secret(\"token\", file = \"token.age\")");
    let error = load_from(&[script], &module(&unmade)).unwrap_err();
    assert!(
        error.contains("make it with `wrath secret generate`"),
        "{error}"
    );
    let error = load_from(&[], &module(generate)).unwrap_err();
    assert!(
        error.contains("making `token`: cannot read `make.sh`"),
        "{error}"
    );
}

#[test]
fn a_module_declares_one_guard() {
    let module = |render: &str| {
        format!(
            "def render(ctx: Context):\n    {render}\n\n\
             module(name = \"app\", options = {{}}, render = render)\n"
        )
    };
    let guard = r#"ctx.guard(["app.service"], before = "app wait", after = "app go")"#;
    let evaluation = load_from(&[], &module(guard)).unwrap();
    let declared = output_of(&evaluation, "app").guard.as_ref().unwrap();
    assert_eq!(declared.units, ["app.service".to_owned()].into());
    assert_eq!(declared.before, "app wait");
    assert_eq!(declared.after.as_deref(), Some("app go"));

    let error = load_from(&[], &module(&format!("{guard}\n    {guard}"))).unwrap_err();
    assert!(error.contains("the module has a guard already"), "{error}");
}

#[test]
fn a_command_runs_a_script_beside_its_module_with_what_it_uses_and_its_input() {
    let module = |args: &str| {
        format!(
            r#"
def render(ctx: Context):
    ctx.command("disks enroll", doc = "Enroll again.", uses = ["jq", "systemd"], {args})

module(name = "app", options = {{}}, render = render)
"#
        )
    };
    let script = ("disks/enroll.sh", "#!/bin/sh\necho enrolled\n");
    let evaluation = load_from(
        &[script],
        &module(r#"run = "disks/enroll.sh", input = {"host": ctx.read("system.hostname")}, root = True"#),
    )
    .unwrap();
    let command = &output_of(&evaluation, "app").commands["disks enroll"];
    assert_eq!(command.text, "#!/bin/sh\necho enrolled\n");
    assert_eq!(command.uses, ["jq".to_owned(), "systemd".to_owned()].into());
    assert_eq!(command.input.to_string(), r#"{ host = "box" }"#);
    assert!(command.root && !command.operation);

    let wrong = |files: &[(&str, &str)], args: &str| load_from(files, &module(args)).unwrap_err();
    assert!(wrong(&[script], r#"run = "../enroll.sh""#).contains("a path inside the modules"));
    assert!(wrong(&[script], r#"run = "disks/missing.sh""#).contains("cannot read"));
    let plain = ("disks/enroll.sh", "echo no interpreter\n");
    assert!(wrong(&[plain], r#"run = "disks/enroll.sh""#).contains("starts with `#!`"));
    let named = load_from(
        &[script],
        &module(r#"run = "disks/enroll.sh""#).replace("disks enroll", "Disks"),
    );
    assert!(named.unwrap_err().contains("one to three words"));
}

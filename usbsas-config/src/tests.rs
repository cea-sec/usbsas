//! Unit tests: defaults, every section, the configuration files and the
//! examples of the documentation of the repository, and invalid
//! configurations.

use super::*;
use std::path::Path;

fn parse(conf: &str) -> Config {
    conf_parse(conf).unwrap_or_else(|err| panic!("{err}\n{conf}"))
}

fn assert_err(conf: &str, msg: &str) {
    let err = conf_parse(conf).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let err = err.to_string();
    assert!(err.contains(msg), "'{err}' doesn't contain '{msg}'\n{conf}");
}

/// Path of a file of the repository.
fn repo_file(path: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(path)
        .display()
        .to_string()
}

const FULL: &str = r#"
out_directory = "/var/tmp/usbsas"
keep_tmp_files = true
max_depth = 5
max_entries = 1000
max_disk_images = 10
lang = "fr"
window_title = "Station"
menu_img = "/usr/share/usbsas/logo.png"

[report]
write_dest = true
write_local = "/var/lib/usbsas/reports"

[[networks]]
description = "Net 1"
longdescr = "First network"
url = "http://127.0.0.1:8042/api/uploadbundle"

[[networks]]
description = "Net 2"
longdescr = "Second network"
url = "https://example.org/upload"
krb_service_name = "HTTP@example.org"

[source_network]
description = "Download"
longdescr = "Download a bundle"
url = "http://127.0.0.1:8042/api/downloadbundle"

[[src_local_dirs]]
path = "/srv/files"
description = "Local"
longdescr = "Local files"

[command]
description = "Save"
longdescr = "Save the tar"
command_bin = "/bin/cp"
command_args = ["%SOURCE_FILE%", "/usbsas_data/"]

[post_copy]
description = "Archive"
command_bin = "/bin/cp"
command_args = ["%SOURCE_FILE%", "/usbsas_archive/"]

[analyzer]
url = "http://127.0.0.1:8042/api/scanbundle"
analyze_usb = true
analyze_net = false
analyze_cmd = true
poll_timeout = 60

[usb_port_accesses]
ports_src = [[3, 2, 5], [2, 3]]
ports_dst = [[4, 3]]
ports_hid = [[3, 3]]

[[filters]]
contain = ["__macosx", "x"]

[[filters]]
start = "lorem ipsum"
end = ".lnk"

[[filters]]
exact = "autorun.inf"

[health]
danger = ["setup_mode"]
warning = ["secure_boot"]

[[faq]]
question = "Who to contact?"
answer = "IT support, extension 1234"

[[faq]]
question = "Qui contacter ?"
answer = "Le support, poste 1234"
lang = "fr"
"#;

// Valid configurations

#[test]
fn defaults() {
    let config = parse("");
    assert_eq!(config.out_directory, "/tmp/usbsas");
    assert_eq!(config.max_depth, 20);
    assert_eq!(config.max_entries, 100_000);
    assert_eq!(config.max_disk_images, 3);
    assert!(config.report.is_none());
    assert!(config.window_title.is_none());
    assert!(config.command.is_none());
    assert!(config.networks.is_none());
    assert!(config.source_network.is_none());
    assert!(config.src_local_dirs.is_none());
    assert!(config.filters.is_none());
    assert!(config.post_copy.is_none());
    assert!(config.analyzer.is_none());
    assert!(config.usb_port_accesses.is_none());
    assert!(config.lang.is_none());
    assert!(config.menu_img.is_none());
    assert!(config.faq.is_none());
    assert!(config.health.is_none());
    assert!(config.keep_tmp_files.is_none());
    assert!(config.available_space.is_none());
    assert!(config.disk_images.is_none());
    assert!(config.session_id.is_none());
}

#[test]
fn full() {
    let config = parse(FULL);
    assert_eq!(config.out_directory, "/var/tmp/usbsas");
    assert_eq!(config.keep_tmp_files, Some(true));
    assert_eq!(config.max_depth, 5);
    assert_eq!(config.max_entries, 1000);
    assert_eq!(config.max_disk_images, 10);
    assert_eq!(config.lang.as_deref(), Some("fr"));
    assert_eq!(config.window_title.as_deref(), Some("Station"));
    assert_eq!(
        config.menu_img.as_deref(),
        Some("/usr/share/usbsas/logo.png")
    );

    let report = config.report.unwrap();
    assert!(report.write_dest);
    assert_eq!(
        report.write_local.as_deref(),
        Some("/var/lib/usbsas/reports")
    );

    let networks = config.networks.unwrap();
    assert_eq!(networks.len(), 2);
    assert_eq!(networks[0].description, "Net 1");
    assert_eq!(networks[0].longdescr, "First network");
    assert_eq!(networks[0].url, "http://127.0.0.1:8042/api/uploadbundle");
    assert!(networks[0].krb_service_name.is_none());
    assert_eq!(
        networks[1].krb_service_name.as_deref(),
        Some("HTTP@example.org")
    );
    let source = config.source_network.unwrap();
    assert_eq!(source.url, "http://127.0.0.1:8042/api/downloadbundle");

    let dirs = config.src_local_dirs.unwrap();
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0].path, "/srv/files");
    assert_eq!(dirs[0].description, "Local");
    assert_eq!(dirs[0].longdescr, "Local files");

    let command = config.command.unwrap();
    assert_eq!(command.description, "Save");
    assert_eq!(command.longdescr, "Save the tar");
    assert_eq!(command.command_bin, "/bin/cp");
    assert_eq!(command.command_args, ["%SOURCE_FILE%", "/usbsas_data/"]);
    let post_copy = config.post_copy.unwrap();
    assert_eq!(post_copy.description, "Archive");
    assert_eq!(post_copy.command_bin, "/bin/cp");
    assert_eq!(
        post_copy.command_args,
        ["%SOURCE_FILE%", "/usbsas_archive/"]
    );

    let analyzer = config.analyzer.unwrap();
    assert_eq!(analyzer.url, "http://127.0.0.1:8042/api/scanbundle");
    assert!(analyzer.krb_service_name.is_none());
    assert!(analyzer.analyze_usb);
    assert!(!analyzer.analyze_net);
    assert!(analyzer.analyze_cmd);
    assert_eq!(analyzer.poll_timeout, 60);

    let ports = config.usb_port_accesses.unwrap();
    assert_eq!(ports.ports_src, Some(vec![vec![3, 2, 5], vec![2, 3]]));
    assert_eq!(ports.ports_dst, Some(vec![vec![4, 3]]));
    assert_eq!(ports.ports_hid, Some(vec![vec![3, 3]]));

    let filters = config.filters.unwrap();
    assert_eq!(filters.len(), 3);
    assert_eq!(
        filters[0].contain,
        Some(vec!["__macosx".into(), "x".into()])
    );
    assert!(filters[0].start.is_none() && filters[0].end.is_none());
    assert_eq!(filters[1].start.as_deref(), Some("lorem ipsum"));
    assert_eq!(filters[1].end.as_deref(), Some(".lnk"));
    assert_eq!(filters[2].exact.as_deref(), Some("autorun.inf"));

    let health = config.health.unwrap();
    assert_eq!(health.danger, Some(vec![HealthCheck::SetupMode]));
    assert_eq!(health.warning, Some(vec![HealthCheck::SecureBoot]));

    let faq = config.faq.unwrap();
    assert_eq!(faq.len(), 2);
    assert_eq!(faq[0].question, "Who to contact?");
    assert_eq!(faq[0].answer, "IT support, extension 1234");
    assert!(faq[0].lang.is_none());
    assert_eq!(faq[1].lang.as_deref(), Some("fr"));
}

#[test]
fn optional_defaults_in_sections() {
    let config = parse(
        "[analyzer]\nurl = \"http://a\"\nanalyze_usb = false\nanalyze_net = false\nanalyze_cmd = false\n\
         [report]\nwrite_dest = false\n\
         [usb_port_accesses]\nports_src = [[1, 2]]\n",
    );
    assert_eq!(config.analyzer.unwrap().poll_timeout, 1800);
    assert!(config.report.unwrap().write_local.is_none());
    let ports = config.usb_port_accesses.unwrap();
    assert!(ports.ports_dst.is_none() && ports.ports_hid.is_none());
}

#[test]
fn repository_configurations() {
    for path in [
        "config.example.toml",
        "usbsas/assets/config.toml",
        "usbsas/tests/resources/config_test.toml",
        "usbsas/tests/resources/config_test_max_depth.toml",
        "usbsas/tests/resources/config_test_max_entries.toml",
    ] {
        let conf = conf_read(&repo_file(path)).unwrap();
        conf_parse(&conf).unwrap_or_else(|err| panic!("{path}: {err}"));
    }
}

/// The commented out sections of the example configurations, uncommented.
#[test]
fn repository_configurations_uncommented() {
    for path in ["config.example.toml", "usbsas/assets/config.toml"] {
        let conf = conf_read(&repo_file(path)).unwrap();
        let uncommented: String = conf
            .lines()
            .map(|line| match line.strip_prefix('#').map(str::trim_start) {
                // "#[section]", "#key = value", and the lines of arrays
                Some(rest)
                    if (rest.starts_with('[') && rest.trim_end().ends_with(']'))
                        || rest.contains(" = ")
                        || (rest.trim().starts_with('"')
                            && (rest.trim().ends_with("\",") || rest.trim().ends_with('"')))
                        || rest.trim() == "]" =>
                {
                    rest
                }
                _ => line,
            })
            .map(|line| format!("{line}\n"))
            .collect();
        let config = conf_parse(&uncommented).unwrap_or_else(|err| panic!("{path}: {err}"));
        assert!(config.source_network.is_some(), "{path}");
        assert!(config.src_local_dirs.is_some(), "{path}");
        assert!(config.command.is_some(), "{path}");
        assert!(config.post_copy.is_some(), "{path}");
        assert!(config.usb_port_accesses.is_some(), "{path}");
    }
}

/// Transfer reports are saved locally by default.
#[test]
fn repository_configurations_write_local() {
    let path = "usbsas/assets/config.toml";
    let conf = conf_read(&repo_file(path)).unwrap();
    let config = conf_parse(&conf).unwrap();
    let report = config.report.expect(path);
    assert_eq!(
        report.write_local.as_deref(),
        Some("/var/lib/usbsas/reports"),
        "{path}"
    );
}

#[test]
fn documentation_examples() {
    let doc = conf_read(&repo_file("doc/configuration.md")).unwrap();
    let mut blocks = 0;
    for block in doc.split("```toml\n").skip(1) {
        let block = block.split("```").next().unwrap();
        conf_parse(block).unwrap_or_else(|err| panic!("{err}\n{block}"));
        blocks += 1;
    }
    assert!(blocks >= 10, "{blocks} examples");
}

// conf_read

#[test]
fn read() {
    let dir = std::env::temp_dir().join(format!("usbsas-config-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    fs::write(&path, "max_depth = 3\n").unwrap();
    let conf = conf_read(&path.display().to_string()).unwrap();
    assert_eq!(parse(&conf).max_depth, 3);
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(
        conf_read(&path.display().to_string()).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

// Invalid configurations

#[test]
fn syntax_errors() {
    for conf in [
        "max_depth =",
        "[analyzer",
        "max_depth = 1\nmax_depth = 2",
        "[report]\nwrite_dest = true\n[report]\nwrite_dest = false",
        "out_directory = \"unterminated",
    ] {
        assert_err(conf, "Couldn't parse config");
    }
}

#[test]
fn wrong_types() {
    for conf in [
        "max_depth = -1",
        "max_depth = \"20\"",
        "max_entries = 1.5",
        "keep_tmp_files = \"yes\"",
        "out_directory = 1",
        "networks = { description = \"a\", longdescr = \"a\", url = \"a\" }",
        "[usb_port_accesses]\nports_src = [[256]]",
        "[usb_port_accesses]\nports_src = [3, 2]",
        "[[filters]]\ncontain = \"x\"",
        "[analyzer]\nurl = \"a\"\nanalyze_usb = 1\nanalyze_net = false\nanalyze_cmd = false",
        "[command]\ndescription = \"a\"\nlongdescr = \"a\"\ncommand_bin = \"/bin/true\"\ncommand_args = \"x\"",
    ] {
        assert_err(conf, "invalid");
    }
}

#[test]
fn missing_mandatory_fields() {
    for (conf, field) in [
        (
            "[[networks]]\ndescription = \"a\"\nlongdescr = \"a\"",
            "url",
        ),
        (
            "[source_network]\nurl = \"a\"\nlongdescr = \"a\"",
            "description",
        ),
        (
            "[[src_local_dirs]]\ndescription = \"a\"\nlongdescr = \"a\"",
            "path",
        ),
        (
            "[command]\ndescription = \"a\"\nlongdescr = \"a\"\ncommand_bin = \"/bin/true\"",
            "command_args",
        ),
        (
            "[post_copy]\ndescription = \"a\"\ncommand_args = []",
            "command_bin",
        ),
        (
            "[analyzer]\nurl = \"a\"\nanalyze_usb = true\nanalyze_net = true",
            "analyze_cmd",
        ),
        ("[report]\nwrite_local = \"/tmp\"", "write_dest"),
    ] {
        assert_err(conf, &format!("missing field `{field}`"));
    }
}

#[test]
fn unknown_fields() {
    // a typo must not silently disable a restriction (ports, filters,
    // analysis) or another option
    for conf in [
        "[usb_port_access]\nports_src = [[1, 2]]",
        "[usb_port_accesses]\nport_src = [[1, 2]]",
        "[[filter]]\nexact = \"autorun.inf\"",
        "[[filters]]\nexacts = \"autorun.inf\"",
        "[[filters]]\nexact = \"autorun.inf\"\nstarts = \"a\"",
        "[analyser]\nurl = \"a\"\nanalyze_usb = true\nanalyze_net = true\nanalyze_cmd = true",
        "[analyzer]\nurl = \"a\"\nanalyze_usb = true\nanalyze_net = true\nanalyze_cmd = true\npoll_timout = 5",
        "max_entry = 10",
        "maxdepth = 2",
        "[report]\nwrite_dest = true\nwrite_locale = \"/tmp\"",
        "[[networks]]\ndescription = \"a\"\nlongdescr = \"a\"\nurl = \"a\"\nkrb_service = \"HTTP@a\"",
        "[source_network]\ndescription = \"a\"\nlongdescr = \"a\"\nurl = \"a\"\nkrb = \"HTTP@a\"",
        "[[src_local_dirs]]\npath = \"/a\"\ndescription = \"a\"\nlongdescr = \"a\"\nrecursive = true",
        "[command]\ndescription = \"a\"\nlongdescr = \"a\"\ncommand_bin = \"/bin/true\"\ncommand_args = []\nargs = []",
        "[post_copy]\ndescription = \"a\"\ncommand_bin = \"/bin/true\"\ncommand_args = []\nlongdescr = \"a\"",
    ] {
        assert_err(conf, "unknown field");
    }
}

#[test]
fn runtime_fields() {
    // set by usbsas, not read from the file
    for conf in [
        "available_space = 1000000",
        "disk_images = 0",
        "session_id = \"0\"",
    ] {
        assert_err(conf, "unknown field");
    }
}

#[test]
fn filter_without_condition() {
    // would filter every file
    for conf in ["[[filters]]", "[[filters]]\ncontain = []"] {
        assert_err(conf, "filter without condition");
    }
    // an empty string is a condition
    parse("[[filters]]\nstart = \"\"");
}

#[test]
fn faq_entry() {
    assert_err(
        "[[faq]]\nquestion = \"q\"\nanswer = \"a\"\nlang = \"de\"",
        "unsupported FAQ lang: de",
    );
    for lang in ["en", "fr", "sl"] {
        parse(&format!(
            "[[faq]]\nquestion = \"q\"\nanswer = \"a\"\nlang = \"{lang}\""
        ));
    }
    // both are needed
    assert!(conf_parse("[[faq]]\nquestion = \"q\"").is_err());
    assert!(conf_parse("[[faq]]\nanswer = \"a\"").is_err());
}

#[test]
fn health() {
    // every check by default, those of HealthCheck::WARNING as warnings
    let health = parse("[health]").health.unwrap();
    let mut checks = health.danger();
    checks.extend(health.warning());
    for check in HealthCheck::ALL {
        assert!(checks.contains(check));
        assert_eq!(
            health.warning().contains(check),
            HealthCheck::WARNING.contains(check)
        );
    }
    assert_eq!(checks.len(), HealthCheck::ALL.len());
    assert!(health.danger().contains(&HealthCheck::SecureBoot));

    // with only one list, the other is empty
    let health = parse("[health]\ndanger = [\"secure_boot\"]")
        .health
        .unwrap();
    assert_eq!(health.danger(), [HealthCheck::SecureBoot]);
    assert_eq!(health.warning(), []);

    assert_err("[health]\ndanger = []", "health without check");
    assert_err(
        "[health]\ndanger = []\nwarning = []",
        "health without check",
    );
    assert_err(
        "[health]\ndanger = [\"secure_boot\", \"secure_boot\"]",
        "duplicate health check: SecureBoot",
    );
    assert_err(
        "[health]\nwarning = [\"secure_boot\", \"secure_boot\"]",
        "duplicate health check: SecureBoot",
    );
    assert_err(
        "[health]\ndanger = [\"secure_boot\"]\nwarning = [\"secure_boot\"]",
        "health check both danger and warning: SecureBoot",
    );
    assert_err("[health]\ndanger = [\"tpm\"]", "unknown health check `tpm`");
    assert_err("[health]\nchecks = []", "unknown field `checks`");
}

#[test]
fn health_net() {
    let health = parse("[health]\nwarning = [\"net/eth0\", \"net/enp0s31f6\"]")
        .health
        .unwrap();
    assert_eq!(
        health.warning(),
        [
            HealthCheck::Net("eth0".into()),
            HealthCheck::Net("enp0s31f6".into())
        ]
    );
    // never done by default
    let health = parse("[health]").health.unwrap();
    assert!(
        health
            .danger()
            .iter()
            .chain(&health.warning())
            .all(|check| !matches!(check, HealthCheck::Net(_)))
    );
    assert_err(
        "[health]\nwarning = [\"net/eth0\", \"net/eth0\"]",
        "duplicate health check: Net(\"eth0\")",
    );
    assert_err(
        "[health]\ndanger = [\"net/eth0\"]\nwarning = [\"net/eth0\"]",
        "health check both danger and warning: Net(\"eth0\")",
    );
    for interface in ["", "..", ".", "a/b", "eth0:1", "a b", "sixteen_chars_xx"] {
        assert_err(
            &format!("[health]\nwarning = [\"net/{interface}\"]"),
            &format!("invalid network interface: `{interface}`"),
        );
    }
    assert_err(
        "[health]\nwarning = [\"net\"]",
        "unknown health check `net`",
    );
}

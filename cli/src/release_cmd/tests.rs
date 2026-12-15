use super::*;

#[test]
fn a_release_prints_each_service_and_never_invents_a_source() {
    let release = json!({
        "name": "orgs/o/projects/p/envs/e/releases/rel_1",
        "status": {"state": "failed", "reason": "auto_halt:unavailable:web"},
        "services": [
            {"service_name": "web", "artifact_digest": "sha256:aa", "source_sha": "b4a3"},
            {"service_name": "api", "artifact_digest": "sha256:bb"}
        ]
    });
    assert_eq!(
            describe(&release),
            "rel_1  failed  (service `web` became unavailable after traffic shifted)\n  fix: Check service logs (`sylphx logs`) and health check responses.\n  web  sha256:aa  b4a3\n  api  sha256:bb  source unknown"
        );
}

#[test]
fn non_live_releases_always_explain_status_without_internal_jargon() {
    for (state, reason) in [
        ("waiting", "admission:waiting_for_in_flight_release"),
        ("rejected", "admission:no_required_checks"),
        ("failed", ""),
        ("rolling_out", ""),
        ("failed", "Knative ksvc HTTPRoute failed in release_v2"),
    ] {
        let release = json!({
            "name": "orgs/o/projects/p/envs/e/releases/rel_1",
            "status": {"state": state, "reason": reason}
        });
        let text = describe(&release);
        assert!(
            text.contains('('),
            "missing human reason for {state}/{reason}: {text}"
        );
        for forbidden in [
            "Knative",
            "HTTPRoute",
            "canonical_default",
            "release_v2",
            "ksvc",
            "admission:",
        ] {
            assert!(
                !text.contains(forbidden),
                "leaked internal jargon `{forbidden}` in: {text}"
            );
        }
    }
}

#[test]
fn the_initial_page_pointer_never_infers_live_from_newest() {
    let page = json!({"releases": [{
        "name": "orgs/o/projects/p/envs/e/releases/rel_newest",
        "status": {"state": "rolling_out", "current_release": "orgs/o/projects/p/envs/e/releases/rel_serving"}
    }]});
    assert_eq!(
        current_release(&page),
        "orgs/o/projects/p/envs/e/releases/rel_serving"
    );
    assert_eq!(current_release(&json!({"releases": []})), "");
    assert_eq!(
        current_release(&json!({"releases": [{"name": "newest", "status": {"state": "live"}}]})),
        ""
    );
}

#[test]
fn status_names_print_live_then_distinct_newest_and_no_empty_line() {
    let live_name = "orgs/o/projects/p/envs/e/releases/rel_serving";
    let newest_name = "orgs/o/projects/p/envs/e/releases/rel_new";
    let live = json!({"name": live_name});
    let newest = json!({"name": newest_name});
    assert_eq!(
        render_status(Some(&live), Some(&newest), live_name, Format::Name),
        format!("{live_name}\n{newest_name}")
    );
    assert_eq!(
        render_status(Some(&live), Some(&live), live_name, Format::Name),
        live_name
    );
    assert_eq!(
        render_status(None, Some(&newest), "", Format::Name),
        newest_name
    );
    assert_eq!(render_status(None, None, "", Format::Name), "");
}

#[test]
fn status_json_retains_both_fields_when_they_name_the_same_release_or_are_empty() {
    let current = "orgs/o/projects/p/envs/e/releases/rel_serving";
    let live = json!({"name": current, "status": {"state": "live"}});
    let newest = json!({"name": current});
    let rendered = render_status(Some(&live), Some(&newest), current, Format::Json);
    assert_eq!(
        serde_json::from_str::<Value>(&rendered).unwrap(),
        json!({"live": live, "newest": newest})
    );
    let empty = render_status(None, None, "", Format::Json);
    assert_eq!(
        serde_json::from_str::<Value>(&empty).unwrap(),
        json!({"live": null, "newest": null})
    );
}

#[test]
fn hostnames_print_only_for_the_current_live_release() {
    let mut release = json!({
        "name": "orgs/o/projects/p/envs/e/releases/rel_1",
        "status": {"state": "live", "current_release": "orgs/o/projects/p/envs/e/releases/rel_1",
            "served_hostnames": ["app.example.com", "api.example.com"]}
    });
    assert_eq!(
        describe(&release),
        "rel_1  live\n  https://app.example.com\n  https://api.example.com"
    );
    release["status"]["current_release"] = json!("orgs/o/projects/p/envs/e/releases/rel_2");
    assert_eq!(describe(&release), "rel_1  live");
    release["status"]["current_release"] = release["name"].clone();
    release["status"]["state"] = json!("rolling_out");
    assert_eq!(
        describe(&release),
        "rel_1  rolling out  (starting new version and verifying health checks)"
    );
}

#[test]
fn a_write_answers_its_release() {
    let op = json!({"done": true, "response": {"name": "orgs/o/projects/p/envs/e/releases/rel_2"}});
    assert_eq!(
        written(&op).unwrap(),
        "orgs/o/projects/p/envs/e/releases/rel_2"
    );
    assert!(written(&json!({"done": true})).is_err());
}

#[test]
fn deploy_help_explains_optional_sizing_without_replacing_explicit_intent() {
    for width in [40, 80, 100, 120] {
        let help = commands()[0]
            .clone()
            .term_width(width)
            .render_long_help()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "may omit tier and storage_gb",
            "Explicit sizing stays repository-owned intent",
            "omitting it never resizes an existing binding",
        ] {
            assert!(help.contains(expected), "width {width}: {help}");
        }
    }
}

#[test]
fn the_three_commands_parse() {
    let mut root = Command::new("sylphx");
    for c in commands() {
        root = root.subcommand(c);
    }
    let m = root
        .clone()
        .try_get_matches_from(["sylphx", "deploy", "--redeploy"])
        .unwrap();
    assert!(m.subcommand_matches("deploy").unwrap().get_flag("redeploy"));
    assert!(root
        .clone()
        .try_get_matches_from(["sylphx", "deploy", "--redeploy", "--commit", "a"])
        .is_err());
    assert!(root
        .try_get_matches_from(["sylphx", "rollback", "--to", "rel_1"])
        .is_ok());
}
#[test]
fn static_directory_excludes_other_sources() {
    for args in [
        vec!["deploy", "dist", "--redeploy"],
        vec!["deploy", "--dir", "dist", "--redeploy"],
        vec!["deploy", "dist", "--commit", "abc"],
        vec!["deploy", "--dir", "dist", "--commit", "abc"],
        vec!["deploy", "dist", "--dir", "other"],
    ] {
        let err = commands()[1]
            .clone()
            .try_get_matches_from(args)
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}

use super::{start_script, user_start_script, ACTION_PATH, REQUIRE_USER, USER_TOOL_PATH};
use std::collections::BTreeMap;
use std::process::Command;

#[test]
fn flint_toolchain_path_is_only_a_default_for_unprivileged_build_actions() {
    const CLEAN: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    const TOOLS: &str =
        "/opt/cargo/bin:/opt/python/bin:/usr/local/go/bin:/usr/lib/postgresql/18/bin";
    let uid = Command::new("/usr/bin/id").arg("-u").output().unwrap();
    assert!(uid.status.success());
    let privileged = uid.stdout == b"0\n";
    for provision in [true, false] {
        let ordinary = start_script(":", provision);
        assert!(!ordinary.contains(TOOLS));
        assert!(!ordinary.contains(REQUIRE_USER));
        assert!(ordinary
            .split_once(ACTION_PATH)
            .unwrap()
            .1
            .contains("sylphx-setup"));
        for explicit in [CLEAN, "", "/custom/bin"] {
            let env = BTreeMap::from([("PATH".to_string(), explicit.to_string())]);
            assert_eq!(
                user_start_script(":", provision, &env),
                format!("{REQUIRE_USER}{ordinary}")
            );
        }
        let user = user_start_script(":", provision, &BTreeMap::new());
        assert_eq!(
            user.replace(USER_TOOL_PATH, ""),
            format!("{REQUIRE_USER}{ordinary}")
        );
        let (before, after) = user.split_once(USER_TOOL_PATH).unwrap();
        assert!(before.contains("sylphx-setup"));
        assert_eq!(after.contains("sylphx-provision"), provision);
    }
    let check = |script: &str, inherited: &str| {
        let output = Command::new("/bin/sh")
            .args(["-ec", &format!("{script}printf %s \"$PATH\"")])
            .env_clear()
            .env("W", "/workspace")
            .env("PATH", inherited)
            .output()
            .unwrap();
        assert!(output.stderr.is_empty());
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    let stock = format!("{TOOLS}:{CLEAN}");
    let dirs = guest_dirs!();
    for (inherited, expected) in [
        (CLEAN, stock.as_str()),
        (&stock, &stock),
        ("/custom/bin", "/custom/bin"),
        ("", ""),
    ] {
        let actual = check(&format!("{REQUIRE_USER}{USER_TOOL_PATH}"), inherited);
        if privileged {
            assert_eq!(actual, (Some(125), String::new()));
        } else {
            assert_eq!(actual, (Some(0), expected.to_owned()));
        }
    }
    let expected = if privileged {
        CLEAN.to_owned()
    } else {
        format!("/workspace/cargo/bin:{CLEAN}")
    };
    let composed = format!("{ACTION_PATH}{dirs}");
    assert_eq!(check(&composed, CLEAN), (Some(0), expected));
    let expected = if privileged {
        format!("/usr/local/go/bin:/usr/lib/postgresql/18/bin:{CLEAN}")
    } else {
        format!("/workspace/cargo/bin:{stock}")
    };
    assert_eq!(check(&composed, &stock), (Some(0), expected));
}

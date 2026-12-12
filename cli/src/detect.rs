//! Zero-config framework & runtime auto-detection for `sylphx init`, `sylphx up`, and `sylphx deploy`.
//!
//! Detects SolidJS/SolidStart, Next.js, Rust, Go, Python, Bun, Node.js, Dockerfile, and Static
//! sites directly from the local project directory without requiring boilerplate `sylphx.toml`.

use std::fs;
use std::path::Path;

use serde::Serialize;

/// Unified Static + Hybrid SSR + Backend API + Cron detection summary (parity
/// with `sylphx_manifest::zero_config` while keeping `clients/` standalone MIT).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnifiedRuntimePlan {
    pub frontend: Option<DetectedProject>,
    pub backend: Option<DetectedProject>,
    pub edge_asset_prefixes: Vec<String>,
    pub crons: Vec<DetectedCronJob>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedCronJob {
    pub path: String,
    pub schedule: String,
    pub service: String,
}

fn next_config_is_static_export(dir: &Path) -> bool {
    for name in ["next.config.ts", "next.config.mjs", "next.config.js"] {
        if let Ok(content) = fs::read_to_string(dir.join(name)) {
            if content.contains("output: 'export'")
                || content.contains("output: \"export\"")
                || content.contains("output:'export'")
                || content.contains("output:\"export\"")
            {
                return true;
            }
        }
    }
    false
}

fn astro_config_is_ssr(dir: &Path, pkg: &serde_json::Value) -> bool {
    const ADAPTERS: &[&str] = &[
        "@astrojs/node",
        "@astrojs/cloudflare",
        "@astrojs/vercel",
        "@astrojs/netlify",
        "@astrojs/deno",
    ];
    if ADAPTERS.iter().any(|dep| has_dep(pkg, dep)) {
        return true;
    }
    for name in ["astro.config.ts", "astro.config.mjs", "astro.config.js"] {
        if let Ok(content) = fs::read_to_string(dir.join(name)) {
            if content.contains("output: 'server'")
                || content.contains("output: \"server\"")
                || content.contains("output: 'hybrid'")
                || content.contains("output: \"hybrid\"")
            {
                return true;
            }
        }
    }
    dir.join("src/pages/api").is_dir()
}

fn has_runtime_dep(pkg: &serde_json::Value, name: &str) -> bool {
    pkg.get("dependencies").and_then(|m| m.get(name)).is_some()
}

fn detect_local_crons(dir: &Path, target_service: &str) -> Vec<DetectedCronJob> {
    let mut out = Vec::new();
    for (file, pointer) in [
        ("sylphx.cron.json", "/crons"),
        ("vercel.json", "/crons"),
        ("package.json", "/sylphx/crons"),
    ] {
        let Ok(raw) = fs::read_to_string(dir.join(file)) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(entries) = doc.pointer(pointer).and_then(serde_json::Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(path) = entry
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|p| p.starts_with('/'))
            else {
                continue;
            };
            let Some(schedule) = entry
                .get("schedule")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| s.split_whitespace().count() == 5)
            else {
                continue;
            };
            let service = entry
                .get("service")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(target_service)
                .to_owned();
            out.push(DetectedCronJob {
                path: path.to_owned(),
                schedule: schedule.to_owned(),
                service,
            });
        }
    }
    out
}

/// Detect a unified Static/Hybrid frontend + Backend API + Edge static offload
/// + Cron plan from a local directory (parity with `sylphx_manifest::zero_config`).
#[must_use]
pub fn detect_unified_runtime(dir: &Path) -> Option<UnifiedRuntimePlan> {
    let frontend = ["", "web", "frontend", "client", "apps/web", "site"]
        .iter()
        .find_map(|sub| {
            let target = if sub.is_empty() {
                dir.to_path_buf()
            } else {
                dir.join(sub)
            };
            let detected = detect_project(&target)?;
            matches!(
                detected.framework.as_str(),
                "solid-start"
                    | "solidjs"
                    | "nextjs"
                    | "nextjs-static"
                    | "nuxt"
                    | "sveltekit"
                    | "remix"
                    | "astro"
                    | "astro-ssr"
                    | "vite-static"
                    | "static"
            )
            .then_some(detected)
        });
    let backend = ["api", "server", "backend", "apps/api", "services/api"]
        .iter()
        .find_map(|sub| {
            let target = dir.join(sub);
            target.is_dir().then(|| detect_project(&target)).flatten()
        })
        .or_else(|| {
            if frontend.is_none() {
                detect_project(dir)
            } else {
                None
            }
        });
    if frontend.is_none() && backend.is_none() {
        return None;
    }
    let edge_asset_prefixes = match frontend.as_ref().map(|f| f.framework.as_str()) {
        Some("solid-start") => vec!["/_solid/assets".to_owned()],
        Some("nextjs") => vec!["/_next/static".to_owned()],
        Some("nuxt") => vec!["/_nuxt".to_owned()],
        Some("sveltekit") => vec!["/_app/immutable".to_owned()],
        Some("remix") => vec!["/assets".to_owned()],
        Some("astro-ssr") => vec!["/_astro".to_owned()],
        _ => Vec::new(),
    };
    let cron_service = if backend.is_some() { "api" } else { "web" };
    let crons = detect_local_crons(dir, cron_service);
    Some(UnifiedRuntimePlan {
        frontend,
        backend,
        edge_asset_prefixes,
        crons,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedProject {
    pub service_name: String,
    pub runtime: String,
    pub framework: String,
    pub package_manager: Option<String>,
    pub build_command: Option<String>,
    pub start_command: Option<String>,
    pub dockerfile_path: Option<String>,
    pub healthcheck_path: String,
    pub port: u16,
    pub output_dir: Option<String>,
}

fn sanitize_service_name(raw: &str) -> String {
    let stripped = raw
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or(raw)
        .trim_start_matches('@');
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in stripped.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "app".to_owned()
    } else {
        trimmed
    }
}

fn dir_service_name(dir: &Path) -> String {
    dir.file_name()
        .and_then(|n| n.to_str())
        .map(sanitize_service_name)
        .unwrap_or_else(|| "app".to_owned())
}

fn parse_dockerfile_port(raw: &str) -> Option<u16> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("EXPOSE ")
            .or_else(|| trimmed.strip_prefix("expose "))
        {
            for token in rest.split_whitespace() {
                let port_str = token.split('/').next().unwrap_or("");
                if let Ok(port) = port_str.parse::<u16>() {
                    if port > 0 {
                        return Some(port);
                    }
                }
            }
        }
    }
    None
}

fn has_dep(pkg: &serde_json::Value, name: &str) -> bool {
    ["dependencies", "devDependencies", "peerDependencies"]
        .iter()
        .any(|sec| pkg.get(sec).and_then(|m| m.get(name)).is_some())
}

fn detect_js_project(dir: &Path) -> Option<DetectedProject> {
    let raw_pkg = fs::read_to_string(dir.join("package.json")).ok()?;
    let pkg: serde_json::Value = serde_json::from_str(&raw_pkg).ok()?;
    let service_name = pkg
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(sanitize_service_name)
        .unwrap_or_else(|| dir_service_name(dir));

    let pm_field = pkg
        .get("packageManager")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let is_bun = dir.join("bun.lock").exists()
        || dir.join("bun.lockb").exists()
        || dir.join("bunfig.toml").exists()
        || pm_field.starts_with("bun@");
    let runtime = if is_bun { "bun" } else { "node" }.to_owned();
    let package_manager = if is_bun {
        "bun"
    } else if dir.join("pnpm-lock.yaml").exists() || pm_field.starts_with("pnpm@") {
        "pnpm"
    } else if dir.join("yarn.lock").exists() || pm_field.starts_with("yarn@") {
        "yarn"
    } else {
        "npm"
    };

    let run_prefix = match package_manager {
        "bun" => "bun run",
        "pnpm" => "pnpm",
        "yarn" => "yarn",
        _ => "npm run",
    };
    let build_command = pkg
        .get("scripts")
        .and_then(|s| s.get("build"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|_| format!("{run_prefix} build"));

    if has_dep(&pkg, "@solidjs/start")
        || (has_dep(&pkg, "solid-js")
            && (has_dep(&pkg, "vinxi") || has_dep(&pkg, "nitro") || has_dep(&pkg, "nitropack")))
    {
        return Some(DetectedProject {
            service_name,
            runtime,
            framework: "solid-start".to_owned(),
            package_manager: Some(package_manager.to_owned()),
            build_command: build_command.or_else(|| Some(format!("{run_prefix} build"))),
            start_command: Some("node .output/server/index.mjs".to_owned()),
            dockerfile_path: None,
            healthcheck_path: "/".to_owned(),
            port: 3000,
            output_dir: Some(".output".to_owned()),
        });
    }

    if has_dep(&pkg, "solid-js")
        && dir.join("index.html").exists()
        && !has_dep(&pkg, "express")
        && !has_dep(&pkg, "hono")
    {
        return Some(DetectedProject {
            service_name,
            runtime,
            framework: "solidjs".to_owned(),
            package_manager: Some(package_manager.to_owned()),
            build_command: build_command.or_else(|| Some(format!("{run_prefix} build"))),
            start_command: None,
            dockerfile_path: None,
            healthcheck_path: "/".to_owned(),
            port: 80,
            output_dir: Some("dist".to_owned()),
        });
    }

    if has_dep(&pkg, "next") {
        if next_config_is_static_export(dir) {
            return Some(DetectedProject {
                service_name,
                runtime,
                framework: "nextjs-static".to_owned(),
                package_manager: Some(package_manager.to_owned()),
                build_command: build_command.or_else(|| Some(format!("{run_prefix} build"))),
                start_command: None,
                dockerfile_path: None,
                healthcheck_path: "/".to_owned(),
                port: 80,
                output_dir: Some("out".to_owned()),
            });
        }
        return Some(DetectedProject {
            service_name,
            runtime,
            framework: "nextjs".to_owned(),
            package_manager: Some(package_manager.to_owned()),
            build_command: build_command.or_else(|| Some(format!("{run_prefix} build"))),
            start_command: Some("node .next/standalone/server.js".to_owned()),
            dockerfile_path: None,
            healthcheck_path: "/".to_owned(),
            port: 3000,
            output_dir: Some(".next/static".to_owned()),
        });
    }

    if has_dep(&pkg, "astro") {
        let is_ssr = astro_config_is_ssr(dir, &pkg);
        return Some(DetectedProject {
            service_name,
            runtime,
            framework: if is_ssr { "astro-ssr" } else { "astro" }.to_owned(),
            package_manager: Some(package_manager.to_owned()),
            build_command: build_command.or_else(|| Some(format!("{run_prefix} build"))),
            start_command: if is_ssr {
                Some("node dist/server/entry.mjs".to_owned())
            } else {
                None
            },
            dockerfile_path: None,
            healthcheck_path: "/".to_owned(),
            port: if is_ssr { 3000 } else { 80 },
            output_dir: Some(if is_ssr { "dist/client" } else { "dist" }.to_owned()),
        });
    }

    let has_runtime_server_dep = [
        "hono",
        "@nestjs/core",
        "fastify",
        "express",
        "elysia",
        "koa",
    ]
    .iter()
    .any(|dep| has_runtime_dep(&pkg, dep));

    if dir.join("index.html").exists() && has_dep(&pkg, "vite") && !has_runtime_server_dep {
        return Some(DetectedProject {
            service_name,
            runtime,
            framework: "vite-static".to_owned(),
            package_manager: Some(package_manager.to_owned()),
            build_command: build_command.or_else(|| Some(format!("{run_prefix} build"))),
            start_command: None,
            dockerfile_path: None,
            healthcheck_path: "/".to_owned(),
            port: 80,
            output_dir: Some("dist".to_owned()),
        });
    }

    let framework = if has_dep(&pkg, "hono") {
        "hono"
    } else if has_dep(&pkg, "@nestjs/core") {
        "nestjs"
    } else if has_dep(&pkg, "fastify") {
        "fastify"
    } else if has_dep(&pkg, "express") {
        "express"
    } else if has_dep(&pkg, "elysia") {
        "elysia"
    } else {
        runtime.as_str()
    };

    Some(DetectedProject {
        service_name,
        runtime: runtime.clone(),
        framework: framework.to_owned(),
        package_manager: Some(package_manager.to_owned()),
        build_command,
        start_command: pkg
            .get("scripts")
            .and_then(|s| s.get("start"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        dockerfile_path: None,
        healthcheck_path: "/healthz".to_owned(),
        port: 3000,
        output_dir: None,
    })
}

fn detect_rust_project(dir: &Path) -> Option<DetectedProject> {
    let raw = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let parsed: toml::Value = raw.parse().ok()?;
    let service_name = parsed
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(sanitize_service_name)
        .unwrap_or_else(|| dir_service_name(dir));
    let deps = parsed.get("dependencies").and_then(toml::Value::as_table);
    let framework = if deps.is_some_and(|d| d.contains_key("axum")) {
        "axum"
    } else if deps.is_some_and(|d| d.contains_key("actix-web")) {
        "actix-web"
    } else if deps.is_some_and(|d| d.contains_key("rocket")) {
        "rocket"
    } else {
        "rust"
    };
    Some(DetectedProject {
        service_name,
        runtime: "rust".to_owned(),
        framework: framework.to_owned(),
        package_manager: Some("cargo".to_owned()),
        build_command: Some("cargo build --release --locked".to_owned()),
        start_command: None,
        dockerfile_path: None,
        healthcheck_path: "/healthz".to_owned(),
        port: 8080,
        output_dir: None,
    })
}

fn detect_go_project(dir: &Path) -> Option<DetectedProject> {
    let raw = fs::read_to_string(dir.join("go.mod")).ok()?;
    let module_line = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("module "))
        .map(str::trim)
        .unwrap_or("app");
    let service_name = sanitize_service_name(module_line);
    let framework = if raw.contains("github.com/gin-gonic/gin") {
        "gin"
    } else if raw.contains("github.com/labstack/echo") {
        "echo"
    } else if raw.contains("github.com/gofiber/fiber") {
        "fiber"
    } else if raw.contains("github.com/go-chi/chi") {
        "chi"
    } else {
        "go"
    };
    Some(DetectedProject {
        service_name,
        runtime: "go".to_owned(),
        framework: framework.to_owned(),
        package_manager: Some("go".to_owned()),
        build_command: Some("go build -o /app/server ./...".to_owned()),
        start_command: Some("/app/server".to_owned()),
        dockerfile_path: None,
        healthcheck_path: "/healthz".to_owned(),
        port: 8080,
        output_dir: None,
    })
}

fn detect_python_project(dir: &Path) -> Option<DetectedProject> {
    let pyproject = fs::read_to_string(dir.join("pyproject.toml")).ok();
    let reqs = fs::read_to_string(dir.join("requirements.txt")).ok();
    if pyproject.is_none()
        && reqs.is_none()
        && !dir.join("uv.lock").exists()
        && !dir.join("poetry.lock").exists()
    {
        return None;
    }
    let combined = format!(
        "{}\n{}",
        pyproject.as_deref().unwrap_or(""),
        reqs.as_deref().unwrap_or("")
    )
    .to_ascii_lowercase();
    let installer = if dir.join("uv.lock").exists() {
        "uv"
    } else if dir.join("poetry.lock").exists() {
        "poetry"
    } else {
        "pip"
    };
    let (framework, start) = if combined.contains("fastapi") {
        (
            "fastapi",
            Some("uvicorn main:app --host 0.0.0.0 --port 8000"),
        )
    } else if combined.contains("django") || dir.join("manage.py").exists() {
        (
            "django",
            Some("gunicorn config.wsgi:application --bind 0.0.0.0:8000"),
        )
    } else if combined.contains("flask") {
        ("flask", Some("gunicorn app:app --bind 0.0.0.0:8000"))
    } else {
        ("python", None)
    };
    Some(DetectedProject {
        service_name: dir_service_name(dir),
        runtime: "python".to_owned(),
        framework: framework.to_owned(),
        package_manager: Some(installer.to_owned()),
        build_command: None,
        start_command: start.map(str::to_owned),
        dockerfile_path: None,
        healthcheck_path: "/healthz".to_owned(),
        port: 8000,
        output_dir: None,
    })
}

/// Auto-detects framework, runtime, buildpack, and default port for zero-config deploy.
#[must_use]
pub fn detect_project(dir: &Path) -> Option<DetectedProject> {
    if let Ok(df) = fs::read_to_string(dir.join("Dockerfile")) {
        let port = parse_dockerfile_port(&df).unwrap_or(8080);
        return Some(DetectedProject {
            service_name: dir_service_name(dir),
            runtime: "dockerfile".to_owned(),
            framework: "dockerfile".to_owned(),
            package_manager: None,
            build_command: None,
            start_command: None,
            dockerfile_path: Some("Dockerfile".to_owned()),
            healthcheck_path: "/healthz".to_owned(),
            port,
            output_dir: None,
        });
    }
    if let Some(js) = detect_js_project(dir) {
        return Some(js);
    }
    if let Some(rust) = detect_rust_project(dir) {
        return Some(rust);
    }
    if let Some(go) = detect_go_project(dir) {
        return Some(go);
    }
    if let Some(py) = detect_python_project(dir) {
        return Some(py);
    }
    if dir.join("index.html").exists() {
        return Some(DetectedProject {
            service_name: dir_service_name(dir),
            runtime: "static".to_owned(),
            framework: "static".to_owned(),
            package_manager: None,
            build_command: None,
            start_command: None,
            dockerfile_path: None,
            healthcheck_path: "/".to_owned(),
            port: 80,
            output_dir: Some(".".to_owned()),
        });
    }
    None
}

/// Renders a unified schema v2 `sylphx.toml` when a repo contains both
/// frontend + backend or cron schedules, otherwise renders the single service.
#[must_use]
pub fn render_unified_sylphx_toml(plan: &UnifiedRuntimePlan, fallback: &DetectedProject) -> String {
    let mut out = render_minimal_sylphx_toml(fallback);
    if !plan.edge_asset_prefixes.is_empty() {
        out.push_str(&format!(
            "# Edge static offload prefixes: {}\n",
            plan.edge_asset_prefixes.join(", ")
        ));
    }
    if !plan.crons.is_empty() {
        for cron in &plan.crons {
            out.push_str(&format!(
                "\n[[compute.schedules]]\nservice = \"{}\"\npath = \"{}\"\ncalendar = {{ kind = \"cron\", expression = \"{}\", timezone = \"UTC\" }}\n",
                cron.service, cron.path, cron.schedule
            ));
        }
    }
    out
}

/// Renders a clean, zero-bloat Sylphx schema v2 `sylphx.toml` from detected metadata.
#[must_use]
pub fn render_minimal_sylphx_toml(detected: &DetectedProject) -> String {
    let mut lines = vec![
        "# Generated by `sylphx` zero-config detector (schema v2)".to_owned(),
        "version = \"2\"".to_owned(),
        String::new(),
        "[ci]".to_owned(),
        "preview_deploys = true".to_owned(),
        String::new(),
        "[[services]]".to_owned(),
        format!("name = \"{}\"", detected.service_name),
        "build_context = \".\"".to_owned(),
        format!("port = {}", detected.port),
        format!("healthcheck_path = \"{}\"", detected.healthcheck_path),
    ];
    if let Some(df) = &detected.dockerfile_path {
        lines.push("buildpack = \"dockerfile\"".to_owned());
        lines.push(format!("dockerfile_path = \"{df}\""));
    } else {
        lines.push("buildpack = \"auto\"".to_owned());
    }
    if let Some(cmd) = &detected.start_command {
        lines.push(format!("start_command = \"{}\"", cmd.replace('"', "\\\"")));
    }
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detects_all_major_zero_config_frameworks_without_boilerplate() {
        // 1. SolidStart + Bun
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("bun.lock"), "").unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"@acme/web-solid","scripts":{"build":"vite build"},"dependencies":{"@solidjs/start":"2.2.3","solid-js":"1.9.20"}}"#,
        )
        .unwrap();
        let solid = detect_project(dir.path()).unwrap();
        assert_eq!(solid.framework, "solid-start");
        assert_eq!(solid.runtime, "bun");
        assert_eq!(solid.port, 3000);
        assert!(render_minimal_sylphx_toml(&solid).contains("preview_deploys = true"));

        // 2. Next.js + pnpm
        let next_dir = tempdir().unwrap();
        fs::write(next_dir.path().join("pnpm-lock.yaml"), "").unwrap();
        fs::write(
            next_dir.path().join("package.json"),
            r#"{"name":"next-app","scripts":{"build":"next build"},"dependencies":{"next":"15.1.0"}}"#,
        )
        .unwrap();
        let next = detect_project(next_dir.path()).unwrap();
        assert_eq!(next.framework, "nextjs");
        assert_eq!(next.package_manager.as_deref(), Some("pnpm"));

        // 3. Rust + Axum
        let rust_dir = tempdir().unwrap();
        fs::write(
            rust_dir.path().join("Cargo.toml"),
            "[package]\nname = \"edge-gw\"\nversion = \"0.1.0\"\n[dependencies]\naxum = \"0.8\"\n",
        )
        .unwrap();
        let rust = detect_project(rust_dir.path()).unwrap();
        assert_eq!(rust.runtime, "rust");
        assert_eq!(rust.framework, "axum");
        assert_eq!(rust.port, 8080);

        // 4. Go + Gin
        let go_dir = tempdir().unwrap();
        fs::write(
            go_dir.path().join("go.mod"),
            "module github.com/acme/orders-api\n\ngo 1.24\nrequire github.com/gin-gonic/gin v1.10.0\n",
        )
        .unwrap();
        let go = detect_project(go_dir.path()).unwrap();
        assert_eq!(go.runtime, "go");
        assert_eq!(go.framework, "gin");
        assert_eq!(go.service_name, "orders-api");

        // 5. Python + FastAPI + uv
        let py_dir = tempdir().unwrap();
        fs::write(py_dir.path().join("uv.lock"), "").unwrap();
        fs::write(
            py_dir.path().join("pyproject.toml"),
            "[project]\nname = \"ml-api\"\ndependencies = [\"fastapi>=0.115\"]\n",
        )
        .unwrap();
        let py = detect_project(py_dir.path()).unwrap();
        assert_eq!(py.runtime, "python");
        assert_eq!(py.framework, "fastapi");
        assert_eq!(py.package_manager.as_deref(), Some("uv"));
        assert_eq!(py.port, 8000);

        // 6. Dockerfile with EXPOSE
        let df_dir = tempdir().unwrap();
        fs::write(
            df_dir.path().join("Dockerfile"),
            "FROM scratch\nEXPOSE 9090/tcp\n",
        )
        .unwrap();
        let df = detect_project(df_dir.path()).unwrap();
        assert_eq!(df.runtime, "dockerfile");
        assert_eq!(df.port, 9090);
        assert!(render_minimal_sylphx_toml(&df).contains("buildpack = \"dockerfile\""));
    }

    #[test]
    fn cli_detector_handles_next_static_export_vite_with_dev_server_and_unified_fullstack() {
        // 1. Next.js static export (`output: 'export'`) must NOT assume standalone server.js
        let next_export = tempdir().unwrap();
        fs::write(
            next_export.path().join("package.json"),
            r#"{"name":"docs","dependencies":{"next":"15.1.0"}}"#,
        )
        .unwrap();
        fs::write(
            next_export.path().join("next.config.ts"),
            "export default { output: 'export' };",
        )
        .unwrap();
        let detected = detect_project(next_export.path()).unwrap();
        assert_eq!(detected.framework, "nextjs-static");
        assert_eq!(detected.port, 80);
        assert_eq!(detected.output_dir.as_deref(), Some("out"));
        assert!(detected.start_command.is_none());

        // 2. Vite SPA with dev-only express mock server -> STILL vite-static (port 80, dist/)
        let vite_dir = tempdir().unwrap();
        fs::write(vite_dir.path().join("index.html"), "<html></html>").unwrap();
        fs::write(
            vite_dir.path().join("package.json"),
            r#"{"name":"spa","devDependencies":{"vite":"^6.0.0","express":"^4.21.0"},"scripts":{"build":"vite build"}}"#,
        )
        .unwrap();
        let vite = detect_project(vite_dir.path()).unwrap();
        assert_eq!(vite.framework, "vite-static");
        assert_eq!(vite.port, 80);
        assert_eq!(vite.output_dir.as_deref(), Some("dist"));
        assert!(vite.start_command.is_none());

        // 3. Unified Fullstack Repo (web/ Vite SPA + api/ Rust Axum + vercel.json cron)
        let full = tempdir().unwrap();
        fs::create_dir_all(full.path().join("web")).unwrap();
        fs::create_dir_all(full.path().join("api")).unwrap();
        fs::write(full.path().join("web/index.html"), "<html></html>").unwrap();
        fs::write(
            full.path().join("web/package.json"),
            r#"{"devDependencies":{"vite":"^6.0.0"},"scripts":{"build":"vite build"}}"#,
        )
        .unwrap();
        fs::write(
            full.path().join("api/Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            full.path().join("vercel.json"),
            r#"{"crons":[{"path":"/api/cron/tick","schedule":"*/5 * * * *"}]}"#,
        )
        .unwrap();
        let unified = detect_unified_runtime(full.path()).expect("unified synthesis");
        assert_eq!(unified.frontend.as_ref().unwrap().framework, "vite-static");
        assert_eq!(unified.backend.as_ref().unwrap().runtime, "rust");
        assert_eq!(unified.crons.len(), 1);
        assert_eq!(unified.crons[0].service, "api");
    }
}

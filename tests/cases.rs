//! Сквозные случаи из `tests/cases.json`: бинарник запускается на копии `tests/fixtures`, обращения к API принимает
//! локальный сервер с ответами из `tests/routes.json`. Сверяются код выхода, stdout, stderr,
//! отправленные запросы и изменённые файлы.
//!
//! `UPDATE_CASES=1 cargo test` перезаписывает ожидаемые результаты, `CASE=<часть имени>`
//! запускает только подходящие случаи.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use walkdir::WalkDir;

const COMMIT: &str = "c0ffee";

struct Route {
    method: String,
    path: String,
    status: u16,
    content_type: String,
    body: String,
}

/// Совпадение пути с шаблоном, где `*` — любая последовательность символов.
fn matches(pattern: &str, path: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = parts.next().and_then(|first| path.strip_prefix(first)) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    for (index, part) in parts.iter().enumerate() {
        if index + 1 == parts.len() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

/// Отвечает на запросы одного соединения, пока клиент его не закроет.
fn serve(stream: TcpStream, routes: &[Route], log: &Mutex<String>) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut stream = stream;
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).ok()? == 0 {
            return Some(());
        }
        let mut words = request_line.split_whitespace();
        let (method, url) = (words.next()?.to_string(), words.next()?.to_string());
        let (mut length, mut content_type) = (0, String::new());
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            let Some((name, value)) = line.trim_end().split_once(':') else {
                break;
            };
            match name.to_lowercase().as_str() {
                "content-length" => length = value.trim().parse().ok()?,
                "content-type" => content_type = value.trim().to_string(),
                _ => {}
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).ok()?;
        let body = String::from_utf8_lossy(&body);
        log.lock().ok()?.push_str(&format!(
            "http {method} {url}\ncontent-type: {content_type}\n\n{body}\n"
        ));

        let path = url
            .split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|at| &rest[at..]))
            .unwrap_or(&url);
        let route = routes
            .iter()
            .find(|route| route.method == method && matches(&route.path, path));
        let (status, kind, reply) = route.map_or((200, "application/json", "{}"), |route| {
            (route.status, route.content_type.as_str(), route.body.as_str())
        });
        let head = format!(
            "HTTP/1.1 {status} Canned\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\r\n",
            reply.len()
        );
        stream.write_all(head.as_bytes()).ok()?;
        stream.write_all(reply.as_bytes()).ok()?;
    }
}

/// Запускает сервер-приёмник и возвращает его адрес и журнал запросов.
fn sink(routes: Arc<Vec<Route>>) -> (String, Arc<Mutex<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = format!("http://{}", listener.local_addr().expect("address"));
    let log = Arc::new(Mutex::new(String::new()));
    let shared = Arc::clone(&log);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (routes, log) = (Arc::clone(&routes), Arc::clone(&shared));
            std::thread::spawn(move || serve(stream, &routes, &log));
        }
    });
    (address, log)
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in WalkDir::new(from)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
    {
        let target = to.join(entry.path().strip_prefix(from).expect("prefix"));
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::copy(entry.path(), target).expect("copy");
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    WalkDir::new(root)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            (
                entry.path().strip_prefix(root).expect("prefix").to_path_buf(),
                std::fs::read(entry.path()).expect("read"),
            )
        })
        .collect()
}

/// Убирает из вывода то, что меняется от запуска к запуску: рабочий каталог и время плана.
fn stable(text: &[u8], cwd: &str) -> String {
    let text = String::from_utf8_lossy(text).replace(cwd, "[CWD]");
    let lines = text
        .split_inclusive('\n')
        .map(|line| match line.split_once("\"created_at\": \"") {
            Some((indent, rest)) => format!(
                "{indent}\"created_at\": \"[TIME]\"{}",
                rest.split_once('"').map_or("", |(_, tail)| tail)
            ),
            None => line.to_string(),
        });
    lines.collect()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn strings(value: &Value) -> impl Iterator<Item = (&String, &str)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, item)| (key, item.as_str().unwrap_or_default()))
}

/// Запускает один случай; возвращает расхождения и случай с фактическими результатами.
fn run(spec: &Value, routes: Arc<Vec<Route>>) -> (Vec<String>, Value) {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let work = tempfile::tempdir().expect("tempdir");
    let cwd = work.path().canonicalize().expect("canonicalize");
    copy_tree(&tests.join("fixtures"), &cwd.join("fixtures"));
    for (path, content) in strings(&spec["files"]) {
        std::fs::create_dir_all(cwd.join(path).parent().expect("parent")).expect("mkdir");
        std::fs::write(cwd.join(path), content).expect("write");
    }
    for path in spec["remove"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        std::fs::remove_file(cwd.join(path)).expect("remove");
    }
    let before = snapshot(&cwd);

    let (proxy, log) = sink(routes);
    let mut command = Command::new(env!("CARGO_BIN_EXE_datalensctl"));
    command
        .current_dir(&cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
        .env("HOME", &cwd)
        .env("http_proxy", &proxy)
        .env("HTTP_PROXY", &proxy)
        .env("CI_COMMIT_SHA", COMMIT);
    command.envs(strings(&spec["env"]));
    let output = command
        .args(
            spec["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
        .output()
        .expect("run");

    let cwd_text = cwd.to_string_lossy();
    let mut written = serde_json::Map::new();
    for (path, content) in snapshot(&cwd) {
        if before.get(&path) != Some(&content) {
            written.insert(
                path.to_string_lossy().into_owned(),
                stable(&content, &cwd_text).into(),
            );
        }
    }
    let mut actual = spec.clone();
    for key in ["status", "stdout", "stderr", "requests", "written"] {
        actual.as_object_mut().expect("case").shift_remove(key);
    }
    actual["status"] = output.status.code().unwrap_or(-1).into();
    let results = [
        ("stdout", Value::from(stable(&output.stdout, &cwd_text))),
        ("stderr", stable(&output.stderr, &cwd_text).into()),
        ("requests", log.lock().expect("log").clone().into()),
        ("written", written.into()),
    ];
    for (key, value) in results {
        let empty =
            value.as_str().is_some_and(str::is_empty) || value.as_object().is_some_and(|map| map.is_empty());
        if !empty {
            actual[key] = value;
        }
    }

    let mut problems = Vec::new();
    for key in ["status", "stdout", "stderr", "requests"] {
        if spec[key] != actual[key] {
            let show = |value: &Value| value.as_str().map_or_else(|| value.to_string(), String::from);
            problems.push(format!(
                "{key}:\n--- expected\n{}\n--- actual\n{}",
                show(&spec[key]),
                show(&actual[key])
            ));
        }
    }
    let (want, got): (BTreeMap<_, _>, BTreeMap<_, _>) = (
        strings(&spec["written"]).collect(),
        strings(&actual["written"]).collect(),
    );
    let paths: std::collections::BTreeSet<_> = want.keys().chain(got.keys()).collect();
    for path in paths {
        if want.get(*path) != got.get(*path) {
            let show = |side: &BTreeMap<&String, &str>| {
                side.get(*path).copied().unwrap_or("(not written)").to_string()
            };
            problems.push(format!(
                "file {path}:\n--- expected\n{}\n--- actual\n{}",
                show(&want),
                show(&got)
            ));
        }
    }
    (problems, actual)
}

#[test]
fn recorded_cases() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let routes: Vec<Value> = serde_json::from_str(&read(&tests.join("routes.json"))).expect("routes.json");
    let text = |route: &Value, key: &str| route[key].as_str().unwrap_or_default().to_string();
    let routes: Vec<Route> = routes
        .iter()
        .map(|route| Route {
            method: text(route, "method"),
            path: text(route, "path"),
            status: route["status"]
                .as_u64()
                .and_then(|status| u16::try_from(status).ok())
                .unwrap_or(200),
            content_type: text(route, "content_type"),
            body: text(route, "body"),
        })
        .collect();
    let routes = Arc::new(routes);
    let (update, filter) = (
        std::env::var_os("UPDATE_CASES").is_some(),
        std::env::var("CASE").unwrap_or_default(),
    );
    let mut all: serde_json::Map<String, Value> =
        serde_json::from_str(&read(&tests.join("cases.json"))).expect("cases.json");
    let selected: Vec<(String, Value)> = all
        .iter()
        .filter(|(name, _)| name.contains(&filter))
        .map(|(name, spec)| (name.clone(), spec.clone()))
        .collect();
    assert!(!selected.is_empty(), "no cases match");

    let mut failures = Vec::new();
    for batch in selected.chunks(16) {
        std::thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|(name, spec)| (name, scope.spawn(|| run(spec, Arc::clone(&routes)))))
                .collect();
            for (name, handle) in handles {
                let (problems, actual) = handle.join().expect("case panicked");
                if update {
                    all.insert(name.clone(), actual);
                } else if !problems.is_empty() {
                    failures.push(format!("== {name}\n{}", problems.join("\n")));
                }
            }
        });
    }
    if update {
        let text = serde_json::to_string_pretty(&all).expect("serialize");
        std::fs::write(tests.join("cases.json"), text + "\n").expect("write");
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        selected.len(),
        failures.join("\n\n")
    );
}

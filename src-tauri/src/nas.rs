use crate::{Library, Song, State};
use serde_json::{json, Value};
use std::{io::Read, sync::Mutex, time::Duration};
use tauri::{Emitter, Manager};
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Session {
    base: String,
    sid: String,
    token: String,
    #[serde(skip)]
    client: reqwest::blocking::Client,
}
#[derive(Default)]
pub struct NasState(Mutex<Option<Session>>);
fn api(s: &Session, params: Vec<(&str, String)>) -> Result<Value, String> {
    let v: Value = s
        .client
        .post(format!("{}/webapi/entry.cgi", s.base))
        .header("X-SYNO-TOKEN", &s.token)
        .form(&params)
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .map_err(|e| e.to_string())?;
    if v["success"] != true {
        return Err(format!("群晖请求失败，错误码 {}", v["error"]["code"]));
    }
    Ok(v["data"].clone())
}
#[tauri::command]
pub async fn connect_nas(
    app: tauri::AppHandle,
    base: String,
    account: String,
    password: String,
    otp: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let url =
            url::Url::parse(&base).map_err(|_| "请输入完整群晖地址，如 http://nas.local:5000")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
        {
            return Err("群晖地址无效".into());
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        let mut s = Session {
            base: base.trim_end_matches('/').to_string(),
            sid: String::new(),
            token: String::new(),
            client,
        };
        let d = api(
            &s,
            vec![
                ("api", "SYNO.API.Auth".into()),
                ("version", "6".into()),
                ("method", "login".into()),
                ("account", account),
                ("passwd", password),
                ("session", "FileStation".into()),
                ("otp_code", otp),
                ("format", "sid".into()),
                ("enable_syno_token", "yes".into()),
            ],
        )?;
        s.sid = d["sid"].as_str().ok_or("登录未返回会话")?.into();
        s.token = d["synotoken"].as_str().unwrap_or("").into();
        let path = app.path().app_data_dir().map_err(|e| e.to_string())?.join("nas-session.json");
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec(&s).map_err(|e| e.to_string())?;
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
        options.open(path).and_then(|mut file| file.write_all(&bytes)).map_err(|e| e.to_string())?;
        *app.state::<NasState>().0.lock().unwrap() = Some(s);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn import_nas(app: tauri::AppHandle, path: String) -> Result<Library, String> {
    if !path.starts_with('/') || path == "/" {
        return Err("请输入共享文件夹路径，如 /music".into());
    }
    crate::update_library(app, Some(format!("nas:{path}")), true).await
}

pub(crate) fn scan_folder(handle: &tauri::AppHandle, path: &str) -> Result<Vec<Song>, String> {
        let session = handle
            .state::<NasState>()
            .0
            .lock()
            .unwrap()
            .clone()
            .ok_or("请先连接群晖")?;
        let mut dirs = vec![path.to_owned()];
        let mut songs = Vec::new();
        let mut visited = std::collections::HashSet::new();
        while let Some(dir) = dirs.pop() {
            if !visited.insert(dir.clone()) {
                continue;
            }
            let mut offset = 0;
            loop {
                let d = api(
                    &session,
                    vec![
                        ("api", "SYNO.FileStation.List".into()),
                        ("version", "2".into()),
                        ("method", "list".into()),
                        ("folder_path", dir.clone()),
                        ("offset", offset.to_string()),
                        ("additional", "[\"size\",\"time\"]".into()),
                        ("limit", "1000".into()),
                        ("_sid", session.sid.clone()),
                    ],
                )?;
                let files = d["files"].as_array().ok_or("目录数据无效")?;
                for f in files {
                    let p = f["path"].as_str().unwrap_or("");
                    let n = f["name"].as_str().unwrap_or("");
                    if f["isdir"] == true {
                        if !n.starts_with('.') && !n.starts_with('@') && !n.starts_with('#') {
                            dirs.push(p.to_string())
                        }
                    } else if crate::library_media(std::path::Path::new(n)) {
                        let title = std::path::Path::new(n)
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        let (artist, title) = title
                            .split_once(" - ")
                            .map(|(a, t)| (a.to_string(), t.to_string()))
                            .unwrap_or(("未知歌手".into(), title.clone()));
                        songs.push(Song {
                            path: format!("nas:{p}"),
                            title,
                            artist,
                            album: dir.rsplit('/').next().unwrap_or("").into(),
                            duration: 0.0,
                            stamp: format!("{}:{}", f["additional"]["size"], f["additional"]["time"]["mtime"]),
                            cover: String::new(),
                            edited: false,
                        });
                    }
                }
                let _ = handle.emit("scan-progress", songs.len());
                offset += files.len();
                if files.is_empty()
                    || offset >= d["total"].as_u64().unwrap_or(offset as u64) as usize
                {
                    break;
                }
            }
        }
    Ok(songs)
}
pub fn stream(
    app: &tauri::AppHandle,
    request: tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    let result = (|| -> Result<tauri::http::Response<Vec<u8>>, String> {
        let path = url::Url::parse(&request.uri().to_string())
            .map_err(|e| e.to_string())?
            .query_pairs()
            .find(|(k, _)| k == "path")
            .map(|(_, v)| v.into_owned())
            .ok_or("缺少路径")?;
        if !app
            .state::<State>()
            .library
            .lock()
            .unwrap()
            .songs
            .iter()
            .any(|s| s.path == format!("nas:{path}"))
        {
            return Err("歌曲不在音乐库".into());
        }
        let session = app
            .state::<NasState>()
            .0
            .lock()
            .unwrap()
            .clone()
            .ok_or("请先连接群晖")?;
        if request.uri().query().unwrap_or("").split('&').any(|v| v == "thumb=1") {
            let response = session.client.get(format!("{}/webapi/entry.cgi", session.base))
                .query(&[("api", "SYNO.FileStation.Thumb"), ("version", "2"), ("method", "get"),
                         ("path", path.as_str()), ("size", "medium"), ("_sid", &session.sid)])
                .header("X-SYNO-TOKEN", &session.token).send().map_err(|e| e.to_string())?;
            let mime = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").split(';').next().unwrap_or("").to_owned();
            if !matches!(mime.as_str(), "image/jpeg" | "image/png" | "image/webp" | "image/gif") {
                return Err("没有缩略图".into());
            }
            let mut image = Vec::new();
            response.take(2 * 1024 * 1024 + 1).read_to_end(&mut image).map_err(|e| e.to_string())?;
            if image.len() > 2 * 1024 * 1024 { return Err("缩略图过大".into()); }
            return tauri::http::Response::builder().header("Content-Type", mime)
                .body(image).map_err(|e| e.to_string());
        }
        let start = request
            .headers()
            .get("range")
            .and_then(|x| x.to_str().ok())
            .and_then(|x| x.strip_prefix("bytes="))
            .and_then(|x| x.split('-').next())
            .and_then(|x| x.parse::<u64>().ok())
            .unwrap_or(0);
        let requested_end = request
            .headers()
            .get("range")
            .and_then(|x| x.to_str().ok())
            .and_then(|x| x.split('-').nth(1))
            .and_then(|x| x.parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        // 自定义协议要等整段返回才能交给播放器。首次取一个小段，连续播放再取大段。
        let chunk_size = if start < 256 * 1024 { 256 * 1024 } else { 2 * 1024 * 1024 };
        let end = requested_end.min(start.saturating_add(chunk_size - 1));
        let r = session
            .client
            .get(format!("{}/webapi/entry.cgi", session.base))
            .query(&[
                ("api", "SYNO.FileStation.Download"),
                ("version", "2"),
                ("method", "download"),
                ("path", &path),
                ("mode", "open"),
                ("_sid", &session.sid),
            ])
            .header("X-SYNO-TOKEN", &session.token)
            .header("Range", format!("bytes={start}-{end}"))
            .send()
            .map_err(|e| e.to_string())?;
        if r.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err("群晖未返回可分段播放的音频数据".into());
        }
        let mut response = tauri::http::Response::builder()
            .status(206)
            .header("Accept-Ranges", "bytes")
            .header("Access-Control-Allow-Origin", "*");
        for key in ["content-type", "content-range"] {
            if let Some(value) = r.headers().get(key) {
                response = response.header(key, value.to_str().unwrap_or(""))
            }
        }
        let mut bytes = Vec::new();
        r.take(2 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err("音频分段超过限制".into());
        }
        response.header("Content-Length", bytes.len()).body(bytes).map_err(|e| e.to_string())
    })();
    result.unwrap_or_else(|e| {
        tauri::http::Response::builder()
            .status(400)
            .body(e.into_bytes())
            .unwrap()
    })
}

#[tauri::command]
pub fn disconnect_nas(app: tauri::AppHandle) {
    if let Ok(dir) = app.path().app_data_dir() { let _ = std::fs::remove_file(dir.join("nas-session.json")); }
    *app.state::<NasState>().0.lock().unwrap() = None;
}
#[tauri::command]
pub async fn browse_nas(app: tauri::AppHandle, path: String) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let s = app
            .state::<NasState>()
            .0
            .lock()
            .unwrap()
            .clone()
            .ok_or("请先登录群晖")?;
        let mut params = vec![
            ("api", "SYNO.FileStation.List".into()),
            ("version", "2".into()),
            (
                "method",
                if path.is_empty() {
                    "list_share"
                } else {
                    "list"
                }
                .into(),
            ),
            ("_sid", s.sid.clone()),
            ("limit", "1000".into()),
        ];
        if !path.is_empty() {
            params.push(("folder_path", path.clone()))
        }
        let d = api(&s, params)?;
        let list = d[if path.is_empty() { "shares" } else { "files" }]
            .as_array()
            .ok_or("目录数据无效")?;
        let folders: Vec<_> = list
            .iter()
            .filter(|f| path.is_empty() || f["isdir"] == true)
            .map(|f| json!({"name":f["name"],"path":f["path"]}))
            .collect();
        Ok(json!({"ok":true,"path":path,"folders":folders,"videoCount":0}))
    })
    .await
    .map_err(|e| e.to_string())?
}

// 仅探测本机私有 IPv4 网段，使用 DSM API 验证设备，避免误报普通网页。
#[tauri::command]
pub async fn discover_nas() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        #[cfg(target_os = "windows")]
        let output = std::process::Command::new("ipconfig").output();
        #[cfg(not(target_os = "windows"))]
        let output = std::process::Command::new("ifconfig").output();
        let output = output.map_err(|e| format!("读取网络接口失败：{e}"))?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut ips = Vec::new();
        for word in text.split_whitespace() {
            if let Ok(ip) = word.parse::<std::net::Ipv4Addr>() {
                if ip.is_private() && !ips.contains(&ip) { ips.push(ip); }
            }
        }
        let mut targets = Vec::new();
        for ip in &ips {
            let octets = ip.octets();
            for last in 1..255u8 {
                let host = format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], last);
                if !targets.contains(&host) { targets.push(host); }
            }
        }
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_millis(900)).build().map_err(|e| e.to_string())?;
        let targets = std::sync::Mutex::new(targets.into_iter());
        let hosts = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..48 {
                let client = &client; let targets = &targets; let hosts = &hosts;
                scope.spawn(move || loop {
                    let Some(ip) = targets.lock().unwrap().next() else { break; };
                    let address = format!("http://{ip}:5000/webapi/query.cgi?api=SYNO.API.Info&version=1&method=query&query=SYNO.API.Auth");
                    if let Ok(response) = client.get(address).send() {
                        if let Ok(value) = response.json::<Value>() {
                            if value["success"] == true && value["data"]["SYNO.API.Auth"].is_object() {
                                hosts.lock().unwrap().push(json!({"ip":ip,"port":5000,"https":false,"name":"群晖 NAS"}));
                            }
                        }
                    }
                });
            }
        });
        Ok(json!({"ok":true,"hosts":hosts.into_inner().unwrap(),"localIps":ips.iter().map(ToString::to_string).collect::<Vec<_>>()}))
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn nas_session(app: tauri::AppHandle) -> Value {
    let state = app.state::<NasState>();
    let mut session = state.0.lock().unwrap();
    if session.is_none() {
        *session = app.path().app_data_dir().ok()
            .and_then(|dir| std::fs::read(dir.join("nas-session.json")).ok())
            .and_then(|bytes| serde_json::from_slice::<Session>(&bytes).ok());
    }
    match session.as_ref() {
        Some(s) => json!({"connected": true, "base": s.base}),
        None => json!({"connected": false}),
    }
}

#[tauri::command]
pub async fn nas_video_frame(app: tauri::AppHandle, path: String) -> Result<tauri::ipc::Response, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    tauri::async_runtime::spawn_blocking(move || {
        let stored = format!("nas:{path}");
        if !app.state::<State>().library.lock().unwrap().songs.iter().any(|s| s.path == stored) {
            return Err("视频不在音乐库".to_string());
        }
        let session = app.state::<NasState>().0.lock().unwrap().clone().ok_or("请先连接群晖")?;
        let mut url = url::Url::parse(&format!("{}/webapi/entry.cgi", session.base)).map_err(|_| "地址无效")?;
        url.query_pairs_mut().extend_pairs([
            ("api", "SYNO.FileStation.Download"), ("version", "2"), ("method", "download"),
            ("mode", "open"), ("path", path.as_str()), ("_sid", &session.sid), ("SynoToken", &session.token),
        ]);
        // 通过标准输入传递地址，进程参数与日志不包含会话凭证。
        let executable = ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"]
            .into_iter().find(|p| std::path::Path::new(p).is_file()).unwrap_or("ffmpeg");
        let mut child = Command::new(executable).args([
            "-loglevel","quiet","-protocol_whitelist","pipe,http,https,tcp,tls",
            "-f","concat","-safe","0","-i","pipe:0","-map","0:v:0","-frames:v","1",
            // 从第五帧开始，在缩小后的图像上跳过几乎全黑的画面。
            "-vf","trim=end=30,select='eq(n,4)+gt(n,4)*gte(t-prev_selected_t,0.75)',crop='min(iw,ih)':'min(iw,ih)',scale=240:240,blackframe=amount=0:threshold=38,metadata=mode=select:key=lavfi.blackframe.pblack:value=96:function=less","-threads","1","-f","image2pipe","-c:v","mjpeg","pipe:1",
        ]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
          .spawn().map_err(|_| "系统解码器不可用")?;
        if let Some(mut input) = child.stdin.take() {
            let _ = writeln!(input, "ffconcat version 1.0\nfile '{}'\noption rw_timeout 8000000", url.as_str().replace('\'', "%27"));
        }
        let frame = child.wait_with_output().map_err(|_| "读取首帧失败")?;
        if !frame.status.success() || !frame.stdout.starts_with(&[0xff,0xd8]) { return Err("没有可解码的首帧".into()); }
        Ok(tauri::ipc::Response::new(frame.stdout))
    }).await.map_err(|e| e.to_string())?
}

// 只为当前选择的视频签发本机地址。群晖会话凭证保留在原生进程内。
#[derive(Default)]
pub struct VideoRelay(Mutex<Option<(String, String, String)>>);

#[tauri::command]
pub fn nas_video_url(app: tauri::AppHandle, path: String) -> Result<String, String> {
    use tiny_http::{Header, Method, Response, Server};
    let stored = format!("nas:{path}");
    if !app.state::<State>().library.lock().unwrap().songs.iter().any(|s| s.path == stored) {
        return Err("视频不在音乐库".into());
    }
    let state = app.state::<VideoRelay>();
    let mut active = state.0.lock().unwrap();
    if let Some((base, token, current)) = active.as_ref() {
        if current == &path { return Ok(format!("{base}/{token}")); }
    }
    let token = uuid::Uuid::new_v4().to_string();
    let base = if let Some((base, _, _)) = active.as_ref() {
        base.clone()
    } else {
        let server = Server::http("127.0.0.1:0").map_err(|e| e.to_string())?;
        let base = format!("http://{}", server.server_addr());
        let handle = app.clone();
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::new();
            for req in server.incoming_requests() {
                let selected = handle.state::<VideoRelay>().0.lock().unwrap().clone();
                let route = req.url().trim_start_matches('/');
                let token = route.strip_suffix("/compatible").unwrap_or(route);
                let compatible = token != route;
                let Some((base, token, path)) = selected.filter(|(_, t, _)| t == token) else {
                    let _ = req.respond(Response::empty(404)); continue;
                };
                if !matches!(req.method(), Method::Get | Method::Head) {
                    let _ = req.respond(Response::empty(405)); continue;
                }
                let session = handle.state::<NasState>().0.lock().unwrap().clone();
                let Some(session) = session else { let _ = req.respond(Response::empty(403)); continue; };
                let client = client.clone();
                std::thread::spawn(move || {
                    if compatible {
                        use std::process::{Command, Stdio};
                        let headers = vec![Header::from_bytes("Content-Type","video/mp4").unwrap(),
                            Header::from_bytes("Access-Control-Allow-Origin","*").unwrap()];
                        if req.method() == &Method::Head {
                            let _ = req.respond(Response::empty(200).with_header(headers[0].clone()).with_header(headers[1].clone()));
                            return;
                        }
                        let program = ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"].into_iter()
                            .find(|p| std::path::Path::new(p).is_file()).unwrap_or("ffmpeg");
                        let result = Command::new(program).args(["-nostdin","-loglevel","error","-i",
                            &format!("{base}/{token}"),"-map","0:v:0","-map","0:a:0?","-c:v","libx264",
                            "-preset","veryfast","-pix_fmt","yuv420p","-g","30","-c:a","aac",
                            "-ac","2","-movflags","frag_keyframe+empty_moov+default_base_moof",
                            "-f","mp4","pipe:1"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
                        if let Ok(mut child) = result {
                            let output = child.stdout.take().unwrap();
                            let _ = req.respond(Response::new(200.into(), headers, output, None, None));
                            let _ = child.kill();
                            let _ = child.wait();
                        } else { let _ = req.respond(Response::empty(503)); }
                        return;
                    }
                    let mut upstream = client.get(format!("{}/webapi/entry.cgi", session.base))
                        .query(&[("api","SYNO.FileStation.Download"),("version","2"),("method","download"),
                            ("mode","open"),("path",&path),("_sid",&session.sid)])
                        .header("X-SYNO-TOKEN", session.token);
                    if let Some(range) = req.headers().iter().find(|h| h.field.equiv("Range")) {
                        upstream = upstream.header("Range", range.value.as_str());
                    }
                    let Ok(body) = upstream.send() else { let _ = req.respond(Response::empty(502)); return; };
                    let mut headers = vec![Header::from_bytes("Access-Control-Allow-Origin","*").unwrap()];
                    for name in ["Content-Type","Content-Range","Accept-Ranges"] {
                        if let Some(value) = body.headers().get(name) {
                            if let Ok(h) = Header::from_bytes(name, value.as_bytes()) { headers.push(h); }
                        }
                    }
                    let len = body.content_length().and_then(|n| usize::try_from(n).ok());
                    let _ = req.respond(Response::new(body.status().as_u16().into(), headers, body, len, None));
                });
            }
        });
        base
    };
    let url = format!("{base}/{token}");
    *active = Some((base, token, path));
    Ok(url)
}

#[tauri::command]
pub async fn library_video_preview(app: tauri::AppHandle, path: String, seconds: u32) -> Result<tauri::ipc::Response, String> {
    if !app.state::<State>().library.lock().unwrap().songs.iter().any(|song| song.path == path) {
        return Err("视频不在音乐库".into());
    }
    let source = match path.strip_prefix("nas:") {
        Some(remote) => nas_video_url(app, remote.to_owned())?,
        None => path,
    };
    tauri::async_runtime::spawn_blocking(move || {
        let program = ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"].into_iter()
            .find(|p| std::path::Path::new(p).is_file()).unwrap_or("ffmpeg");
        let output = std::process::Command::new(program)
            .args(["-nostdin","-loglevel","error","-ss",&seconds.to_string(),"-i",&source,
                "-map","0:v:0","-frames:v","1","-vf","scale=448:-2","-threads","1",
                "-pix_fmt","yuvj420p","-c:v","mjpeg","-f","image2pipe","pipe:1"])
            .output().map_err(|_| "预览解码器不可用")?;
        if !output.status.success() || !output.stdout.starts_with(&[0xff, 0xd8]) {
            return Err("此时间点没有可读取的画面".to_owned());
        }
        Ok(tauri::ipc::Response::new(output.stdout))
    }).await.map_err(|e| e.to_string())?
}

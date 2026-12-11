//! Scotty/Google Nearby process adapter. No radio or wire protocol lives here.
use std::{collections::{HashMap, HashSet}, path::PathBuf, process::Stdio,
    sync::{atomic::{AtomicU64, Ordering}, Arc, Mutex}, time::Duration};
use anyhow::{anyhow, Context};
use rqs_lib::{channel::{ChannelMessage, Message, MessageClient, TransferAction, TransferKind},
    hdl::info::{FileState, TransferFile, TransferMetadata, TransferPayload, TransferPayloadKind},
    utils::RemoteDeviceInfo, DeviceType, EndpointInfo, OutboundPayload, SendInfo, TransferState, Visibility};
use serde_json::{json, Value};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, process::{Child, ChildStdin, Command},
    sync::{broadcast, mpsc, oneshot, watch, Mutex as AsyncMutex}};

type Reply = oneshot::Sender<Result<Value, String>>;
type EndpointSink = Arc<Mutex<Option<broadcast::Sender<EndpointInfo>>>>;

pub struct BridgeClient {
    input: AsyncMutex<ChildStdin>,
    pending: Mutex<HashMap<String, Reply>>,
    sequence: AtomicU64,
    cancelled_files: Mutex<HashSet<(String, i64)>>,
}

impl BridgeClient {
    pub async fn call(&self, command: &str, mut request: Value) -> Result<Value, String> {
        let id = self.sequence.fetch_add(1, Ordering::Relaxed).to_string();
        request["command"] = json!(command);
        request["request_id"] = json!(id);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let mut line = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        line.push(b'\n');
        if let Err(e) = self.input.lock().await.write_all(&line).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(format!("Nearby backend is unavailable: {e}"));
        }
        let result = tokio::time::timeout(Duration::from_secs(30), rx).await;
        self.pending.lock().unwrap().remove(&id);
        match result {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err("Nearby backend stopped".into()),
            Err(_) => Err(format!("Nearby backend did not finish {command}")),
        }
    }

    pub async fn send_files(&self, info: SendInfo) -> Result<(), String> {
        let OutboundPayload::Files(files) = info.ob;
        if files.is_empty() { return Err("No files selected".into()); }
        for path in &files {
            let metadata = std::fs::metadata(path).map_err(|e| format!("Cannot read {path}: {e}"))?;
            if !metadata.is_file() { return Err(format!("Not a regular file: {path}")); }
        }
        self.call("send_files", json!({"target": info.id, "files": files})).await?;
        Ok(())
    }

    pub async fn action(&self, message: ChannelMessage) -> Result<(), String> {
        let Message::Lib { action } = message.msg else { return Ok(()); };
        let mut request = json!({"target": message.id});
        let command = match action {
            TransferAction::ConsentAccept => "accept",
            TransferAction::ConsentDecline => "reject",
            TransferAction::TransferCancel => "cancel",
            TransferAction::FileCancel(file_id) => {
                request["file_id"] = json!(file_id.to_string());
                self.cancelled_files.lock().unwrap().insert((message.id.clone(), file_id));
                "cancel_file"
            }
        };
        let result = self.call(command, request).await;
        if result.is_err() {
            if let TransferAction::FileCancel(file_id) = action {
                self.cancelled_files.lock().unwrap().remove(&(message.id, file_id));
            }
        }
        result.map(|_| ())
    }
}

pub struct ScottyBackend {
    pub message_sender: broadcast::Sender<ChannelMessage>,
    pub visibility_sender: Arc<Mutex<watch::Sender<Visibility>>>,
    client: Option<Arc<BridgeClient>>,
    child: Option<Child>,
    name: Mutex<String>,
    download_path: Option<PathBuf>,
    endpoint_sink: EndpointSink,
    targets: Arc<Mutex<HashMap<String, EndpointInfo>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ScottyBackend {
    pub fn new(visibility: Visibility, _port: Option<u32>, download_path: Option<PathBuf>, name: Option<String>) -> Self {
        let (message_sender, _) = broadcast::channel(256);
        let (visibility_sender, _) = watch::channel(visibility);
        Self { message_sender, visibility_sender: Arc::new(Mutex::new(visibility_sender)),
            client: None, child: None, name: Mutex::new(name.unwrap_or_else(||
                sys_metrics::host::get_hostname().unwrap_or_else(|_| "Linux".into()))),
            download_path, endpoint_sink: Arc::new(Mutex::new(None)),
            targets: Arc::new(Mutex::new(HashMap::new())), tasks: Vec::new() }
    }

    pub fn client(&self) -> Result<Arc<BridgeClient>, String> {
        self.client.clone().ok_or_else(|| "Nearby backend has not started".into())
    }

    pub fn set_bind<S: AsRef<str>>(&mut self, _bind: &[S]) {}

    pub async fn run(&mut self) -> anyhow::Result<(mpsc::Sender<SendInfo>, broadcast::Receiver<()>)> {
        let executable = std::env::var_os("QUICKSHARE_BACKEND").map(PathBuf::from)
            .unwrap_or(std::env::current_exe()?.parent().context("No executable directory")?.join("quickshare-backend"));
        let mut child = Command::new(&executable).stdin(Stdio::piped()).stdout(Stdio::piped())
            .stderr(Stdio::inherit()).kill_on_drop(true).spawn()
            .with_context(|| format!("Cannot start Scotty backend {}", executable.display()))?;
        let input = child.stdin.take().context("No backend input")?;
        let output = child.stdout.take().context("No backend output")?;
        let client = Arc::new(BridgeClient { input: AsyncMutex::new(input), pending: Mutex::new(HashMap::new()),
            sequence: AtomicU64::new(1), cancelled_files: Mutex::new(HashSet::new()) });
        let rpc = client.clone();
        let messages = self.message_sender.clone();
        let sink = self.endpoint_sink.clone();
        let targets = self.targets.clone();
        self.tasks.push(tokio::spawn(async move {
            let mut lines = BufReader::new(output).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let event = match serde_json::from_str::<Value>(&line) {
                    Ok(event) => event,
                    Err(e) => { warn!("Invalid backend event: {e}"); continue; }
                };
                match event["event"].as_str().unwrap_or("") {
                    "result" => {
                        if let Some(id) = event["request_id"].as_str() {
                            if let Some(reply) = rpc.pending.lock().unwrap().remove(id) {
                                let result = if event["ok"] == true { Ok(event.clone()) }
                                    else { Err(event["message"].as_str().unwrap_or("Nearby command failed").to_owned()) };
                                let _ = reply.send(result);
                            }
                        }
                    }
                    "target" => {
                        if let Some(endpoint) = endpoint_from_event(&event) {
                            targets.lock().unwrap().insert(endpoint.id.clone(), endpoint.clone());
                            if let Some(sender) = sink.lock().unwrap().as_ref() { let _ = sender.send(endpoint); }
                        }
                    }
                    "target_lost" => {
                        if let Some(mut endpoint) = event["id"].as_str().and_then(|id| targets.lock().unwrap().remove(id)) {
                            endpoint.present = Some(false);
                            if let Some(sender) = sink.lock().unwrap().as_ref() { let _ = sender.send(endpoint); }
                        }
                    }
                    "transfer" => {
                        if let Some(message) = transfer_from_event(&event, &rpc.cancelled_files.lock().unwrap()) {
                            let _ = messages.send(message);
                        }
                    }
                    _ => warn!("Unknown backend event"),
                }
            }
            error!("Scotty backend event stream closed");
            for (_, reply) in rpc.pending.lock().unwrap().drain() { let _ = reply.send(Err("Nearby backend stopped".into())); }
        }));
        self.child = Some(child);
        self.client = Some(client.clone());
        let visible = *self.visibility_sender.lock().unwrap().borrow() != Visibility::Invisible;
        client.call("initialize", json!({"name": self.get_device_name(), "visible": visible,
            "save_path": self.download_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()}))
            .await.map_err(|e| anyhow!(e))?;
        info!("Scotty backend ready: Google Nearby Sharing + Connections, Linux radios, Wi-Fi preservation enabled");

        // Notifications use the same action channel as the existing UI.
        let rpc = client.clone();
        let mut actions = self.message_sender.subscribe();
        self.tasks.push(tokio::spawn(async move {
            loop {
                match actions.recv().await {
                    Ok(message) if matches!(message.msg, Message::Lib { .. }) => {
                        if let Err(e) = rpc.action(message).await { error!("Nearby action failed: {e}"); }
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => (),
                    Err(_) => break,
                }
            }
        }));
        let (send, mut queue) = mpsc::channel::<SendInfo>(10);
        self.tasks.push(tokio::spawn(async move {
            while let Some(info) = queue.recv().await {
                if let Err(e) = client.send_files(info).await { error!("Nearby send failed: {e}"); }
            }
        }));
        // Kept for the notification contract; Nearby owns fast-init scanning.
        let (ble, receiver) = broadcast::channel(1);
        self.tasks.push(tokio::spawn(async move { let _keepalive = ble; std::future::pending::<()>().await; }));
        Ok((send, receiver))
    }

    pub fn discovery(&mut self, sender: broadcast::Sender<EndpointInfo>) -> anyhow::Result<()> {
        self.client().map_err(|e| anyhow!(e))?;
        *self.endpoint_sink.lock().unwrap() = Some(sender.clone());
        for target in self.targets.lock().unwrap().values() { let _ = sender.send(target.clone()); }
        Ok(())
    }

    pub fn stop_discovery(&mut self) {
        *self.endpoint_sink.lock().unwrap() = None;
        self.targets.lock().unwrap().clear();
        self.background_call("stop_discovery", json!({}));
    }

    fn background_call(&self, command: &'static str, request: Value) {
        if let Ok(client) = self.client() {
            tokio::spawn(async move { if let Err(e) = client.call(command, request).await { error!("{command}: {e}"); } });
        }
    }

    pub fn change_visibility(&mut self, value: Visibility) {
        self.visibility_sender.lock().unwrap().send_replace(value);
        self.background_call("visibility", json!({"visible": value != Visibility::Invisible}));
    }
    pub fn get_device_name(&self) -> String { self.name.lock().unwrap().clone() }
    pub fn set_device_name(&self, name: String) {
        *self.name.lock().unwrap() = name.clone();
        self.background_call("name", json!({"name": name}));
    }
    pub fn set_download_path(&self, path: Option<PathBuf>) {
        self.background_call("save_path", json!({"path": path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()}));
    }
    pub async fn stop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = tokio::time::timeout(Duration::from_secs(18), client.call("shutdown", json!({}))).await;
        }
        if let Some(mut child) = self.child.take() {
            if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() { let _ = child.kill().await; }
        }
        for task in self.tasks.drain(..) { task.abort(); }
    }
}

fn device_type(raw: u64) -> DeviceType {
    match raw { 1 => DeviceType::Phone, 2 => DeviceType::Tablet, 3 => DeviceType::Laptop, _ => DeviceType::Unknown }
}

fn endpoint_from_event(event: &Value) -> Option<EndpointInfo> {
    let target = &event["target"];
    let id = target["id"].as_str()?.to_owned();
    Some(EndpointInfo { fullname: format!("nearby:{id}"), id, name: target["name"].as_str().map(str::to_owned),
        ip: None, port: None, rtype: Some(device_type(target["device_type"].as_u64().unwrap_or(0))),
        present: Some(!target["receive_disabled"].as_bool().unwrap_or(false)),
        // Opaque route marker. Only Google Connections selects the transport.
        ble_addr: Some("nearby".into()), ble_psm: None })
}

fn transfer_from_event(event: &Value, cancelled: &HashSet<(String, i64)>) -> Option<ChannelMessage> {
    let id = event["id"].as_str()?.to_owned();
    let incoming = event["incoming"].as_bool()?;
    let status = event["status"].as_u64()?;
    let state = match status {
        0 | 1 => TransferState::Initial,
        2 if incoming => TransferState::WaitingForUserConsent,
        2 | 3 => TransferState::SentIntroduction,
        4 if incoming => TransferState::ReceivingFiles,
        4 => TransferState::SendingFiles,
        5 => TransferState::Finished,
        7 => TransferState::Rejected,
        8 => TransferState::Cancelled,
        _ => TransferState::Disconnected,
    };
    let files = event["files"].as_array().cloned().unwrap_or_default();
    let file_states = files.iter().filter_map(|file| {
        let file_id = file["id"].as_str()?.parse::<i64>().ok()?;
        Some(TransferFile { id: file_id, name: file["name"].as_str()?.to_owned(),
            state: if cancelled.contains(&(id.clone(), file_id)) { FileState::Cancelled }
                else if status == 5 { FileState::Complete } else { FileState::Pending } })
    }).collect();
    let paths: Vec<String> = files.iter().filter_map(|f| f["path"].as_str().filter(|s| !s.is_empty()).map(str::to_owned)).collect();
    let texts = event["texts"].as_array();
    let text = texts.and_then(|t| t.first());
    let payload = if !files.is_empty() {
        Some(TransferPayload::Files(files.iter().filter_map(|f| f["name"].as_str().map(str::to_owned)).collect()))
    } else { text.map(|text| if text["type"] == 2 { TransferPayload::Url(text["body"].as_str().unwrap_or("").into()) }
        else { TransferPayload::Text(text["body"].as_str().unwrap_or("").into()) }) };
    let destination = paths.first().and_then(|p| std::path::Path::new(p).parent()).map(|p| p.to_string_lossy().into_owned());
    Some(ChannelMessage { id: id.clone(), msg: Message::Client(MessageClient {
        kind: if incoming { TransferKind::Inbound } else { TransferKind::Outbound }, state: Some(state),
        metadata: Some(TransferMetadata { id, source: Some(RemoteDeviceInfo { name: event["name"].as_str().unwrap_or("Unknown").into(),
            device_type: device_type(event["device_type"].as_u64().unwrap_or(0)) }),
            pin_code: event["token"].as_str().filter(|s| !s.is_empty()).map(str::to_owned),
            payload_kind: if files.is_empty() { TransferPayloadKind::Text } else { TransferPayloadKind::Files },
            payload_preview: text.and_then(|t| t["title"].as_str()).map(str::to_owned), payload,
            destination: if incoming { destination } else { None }, saved_paths: if incoming && !paths.is_empty() { Some(paths) } else { None },
            skipped_empty_files: 0, file_states, total_bytes: event["total_bytes"].as_u64().unwrap_or(0),
            ack_bytes: event["transferred_bytes"].as_u64().unwrap_or(0) }) }) })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_64_bit_ids_and_requires_consent_before_receiving() {
        let event = json!({"id":"9007199254740997","incoming":true,"status":2,"name":"Android Device", "device_type":1,
            "token":"1234", "files":[{"id":"9223372036854775806","name":"test.txt","path":"","size":12}], "total_bytes":12});
        let message = transfer_from_event(&event, &HashSet::new()).unwrap();
        let Message::Client(client) = message.msg else { panic!() };
        assert_eq!(client.state, Some(TransferState::WaitingForUserConsent));
        let metadata = client.metadata.unwrap();
        assert_eq!(metadata.file_states[0].id, 9223372036854775806);
        assert_eq!(metadata.pin_code.as_deref(), Some("1234"));
        assert!(metadata.saved_paths.is_none());
    }
    #[test]
    fn completed_receive_uses_real_saved_path_and_keeps_cancelled_file_state() {
        let event = json!({"id":"12","incoming":true,"status":5,"name":"Android Device", "files":[
            {"id":"1","name":"a.txt","path":"/tmp/received/a (1).txt"},
            {"id":"2","name":"b.txt","path":""}], "total_bytes":42,"transferred_bytes":42});
        let cancelled = HashSet::from([("12".into(), 2)]);
        let message = transfer_from_event(&event, &cancelled).unwrap();
        let Message::Client(client) = message.msg else { panic!() };
        assert_eq!(client.state, Some(TransferState::Finished));
        let metadata = client.metadata.unwrap();
        assert_eq!(metadata.saved_paths.unwrap(), vec!["/tmp/received/a (1).txt"]);
        assert_eq!(metadata.file_states[1].state, FileState::Cancelled);
    }
}

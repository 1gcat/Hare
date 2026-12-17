//! 宿主侧并发派发与反压集成测试。

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};

use hare_plugin_host::client::{IncomingRequest, JsonRpcClient};
use hare_plugin_host::host_dispatch::HostCallHandler;
use hare_plugin_host::process::spawn_incoming_dispatchers;
use hare_plugin_host::transport::codec::read_frame;
use hare_plugin_protocol::codec::encode_frame;
use hare_plugin_protocol::jsonrpc::{Message, Request, RequestId, Response};
use hare_plugin_protocol::methods::host;
use hare_plugin_protocol::{codes, to_raw, JsonRpcError, RawValue};

/// 测试用 HostCallHandler：模拟慢 `host/model.chat`（2s）与即时 `host/log` / `host/i18n.get_locale`。
struct SlowAndFastHostHandler {
    slow_entered: Arc<Notify>,
}

#[async_trait::async_trait]
impl HostCallHandler for SlowAndFastHostHandler {
    async fn handle_host_call(
        &self,
        method: &str,
        _params: Option<Box<RawValue>>,
    ) -> Result<Option<Box<RawValue>>, JsonRpcError> {
        match method {
            host::MODEL_CHAT => {
                self.slow_entered.notify_waiters();
                tokio::time::sleep(Duration::from_secs(2)).await;
                Ok(Some(
                    to_raw(&serde_json::json!({ "text": "done" })).unwrap(),
                ))
            }
            host::LOG => Ok(None),
            host::GET_LOCALE => Ok(Some(to_raw(&serde_json::json!("zh-Hans")).unwrap())),
            other => Err(JsonRpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("unknown host method: {other}"),
            )),
        }
    }
}

async fn write_plugin_frame(writer: &mut tokio::io::DuplexStream, msg: &Message) {
    let payload = serde_json::to_vec(msg).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        writer.write_all(&encode_frame(&payload)).await.unwrap();
        writer.flush().await.unwrap();
    })
    .await
    .expect("write_plugin_frame must complete within 2s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_concurrent_dispatch_does_not_block_other_host_calls_during_slow_call() {
    let (h2p_w, h2p_r) = tokio::io::duplex(256 * 1024);
    let (mut p2h_w, p2h_r) = tokio::io::duplex(256 * 1024);

    let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>(64);
    let (notif_tx, notif_rx) = mpsc::channel::<(String, Option<Box<RawValue>>)>(64);
    let client = JsonRpcClient::new(BufReader::new(p2h_r), h2p_w, req_tx, notif_tx);

    let slow_entered = Arc::new(Notify::new());
    let handler: Arc<dyn HostCallHandler> = Arc::new(SlowAndFastHostHandler {
        slow_entered: slow_entered.clone(),
    });
    let (_req_handle, _notif_handle) =
        spawn_incoming_dispatchers(client.clone(), handler, req_rx, notif_rx);

    let mut plugin_rx = BufReader::new(h2p_r);

    // 1. 发送 1 个慢 host/model.chat (2s)
    let slow_notified = slow_entered.notified();
    write_plugin_frame(
        &mut p2h_w,
        &Message::Request(
            Request::with_params(1u64, host::MODEL_CHAT, &serde_json::json!({})).unwrap(),
        ),
    )
    .await;
    tokio::time::timeout(Duration::from_millis(500), slow_notified)
        .await
        .expect("slow host/model.chat should start executing");

    // 2. 慢调用执行期间并发发送 host/log 与 host/i18n.get_locale，应在 < 100ms 完成
    let fast_start = Instant::now();
    write_plugin_frame(
        &mut p2h_w,
        &Message::Request(Request::with_params(2u64, host::LOG, &serde_json::json!({})).unwrap()),
    )
    .await;
    write_plugin_frame(
        &mut p2h_w,
        &Message::Request(Request::new(3u64, host::GET_LOCALE, None)),
    )
    .await;

    let mut fast_ids = Vec::new();
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_millis(100), read_frame(&mut plugin_rx))
            .await
            .expect("fast host calls must complete in < 100ms while slow host/model.chat runs")
            .unwrap();
        let Message::Response(resp) = serde_json::from_slice(&frame).unwrap() else {
            panic!("expected Response");
        };
        assert!(resp.error.is_none());
        fast_ids.push(resp.id);
    }
    assert!(fast_ids.contains(&RequestId::Number(2)));
    assert!(fast_ids.contains(&RequestId::Number(3)));
    assert!(fast_start.elapsed() < Duration::from_millis(100));

    // 3. 占满 16 个并发槽位，再突发 >64（90 个）慢 host/model.chat 请求，read_loop 不得阻塞
    for i in 10..25u64 {
        write_plugin_frame(
            &mut p2h_w,
            &Message::Request(
                Request::with_params(i, host::MODEL_CHAT, &serde_json::json!({})).unwrap(),
            ),
        )
        .await;
    }
    // 稍微让 dispatcher 拉满 16 槽位
    tokio::time::sleep(Duration::from_millis(20)).await;

    for i in 100..190u64 {
        write_plugin_frame(
            &mut p2h_w,
            &Message::Request(
                Request::with_params(i, host::MODEL_CHAT, &serde_json::json!({})).unwrap(),
            ),
        )
        .await;
    }

    // 紧接着发起宿主→插件调用，并在对端立即回响应，验证 read_loop 仍畅通无阻
    let client_for_call = client.clone();
    let ping_call = tokio::spawn(async move {
        client_for_call
            .call::<_, serde_json::Value>(
                "plugin/ping",
                serde_json::Value::Null,
                Duration::from_millis(300),
            )
            .await
    });

    // 读取帧直到收到宿主的 plugin/ping 请求，同时统计溢满回错数量
    let mut overflow_errors = 0usize;
    let mut got_ping = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        let frame = tokio::time::timeout(Duration::from_millis(200), read_frame(&mut plugin_rx))
            .await
            .expect("read/write loop must stay responsive")
            .unwrap();
        match serde_json::from_slice::<Message>(&frame).unwrap() {
            Message::Request(req) if req.method == "plugin/ping" => {
                write_plugin_frame(
                    &mut p2h_w,
                    &Message::Response(
                        Response::with_result(req.id, &serde_json::json!("pong")).unwrap(),
                    ),
                )
                .await;
                got_ping = true;
                if overflow_errors > 0 {
                    break;
                }
            }
            Message::Response(resp) => {
                if let Some(err) = resp.error {
                    if err.code == codes::INTERNAL_ERROR
                        && err.message.contains("host call queue full")
                    {
                        overflow_errors += 1;
                    }
                }
                if got_ping && overflow_errors > 0 {
                    break;
                }
            }
            _ => {}
        }
    }

    let ping_res = tokio::time::timeout(Duration::from_millis(300), ping_call)
        .await
        .expect("read_loop must not block during >64 burst")
        .unwrap()
        .expect("plugin/ping call must succeed");
    assert_eq!(ping_res, serde_json::json!("pong"));
    assert!(
        overflow_errors > 0,
        "burst > 64 while 16 permits saturated must emit host call queue full errors"
    );
}

# Session ONVIF 设备与实时预览

`gmv-session-onvif` 通过 WS-Discovery 或手动提供的 Device Service 地址接入设备。设备信息、Media1/Media2 通道及档位目录保存在 Session 独立的 SQLite 文件。实时预览使用 Media1 或 Media2 返回的档位地址。Stream 通过 RTSP/TCP 接收视频，浏览器通过 Guard 签发的播放票据直连 Stream。

## 本机凭据登记和更新

每台设备使用一个凭据引用，例如 `ipc-lab`。引用由 1 至 64 个字母、数字、下划线或连字符组成。先在仅当前用户可访问的 tmpfs 临时目录中创建凭据文件。

```bash
umask 077
onvif_creds=$(mktemp -d /dev/shm/gmv-onvif-credentials.XXXXXX)
touch "$onvif_creds/ipc-lab"
chmod 0600 "$onvif_creds/ipc-lab"
```

使用关闭交换文件、备份和历史记录的本地编辑器填写以下 JSON，将占位值换成固定设备账号和已批准的设备 IP。`authentication` 可取 `digest` 或 `ws_security`。

```json
{
  "username": "REPLACE_WITH_DEVICE_ACCOUNT",
  "password": "REPLACE_WITH_DEVICE_PASSWORD",
  "authentication": "digest",
  "device_ips": ["192.0.2.10"]
}
```

使用 systemd 时，直接从文件生成加密凭据并清理临时明文。

```bash
sudo install -d -m 0700 /etc/gmv-onvif/credentials
sudo systemd-creds encrypt --name=ipc-lab \
  "$onvif_creds/ipc-lab" /etc/gmv-onvif/credentials/ipc-lab.cred &&
  rm "$onvif_creds/ipc-lab" &&
  rmdir "$onvif_creds"
```

将下列指令加入 Session 服务的 `[Service]` 段。

```ini
LoadCredentialEncrypted=ipc-lab:/etc/gmv-onvif/credentials/ipc-lab.cred
```

本地前台测试可将临时目录路径填入 `onvif.credentials_dir`，并以目录所有者运行 Session。更新时先在同一受控目录生成新文件，再原子替换旧文件。更换加密凭据后重启 Session。跨网段迁址时先在凭据中批准新 IP，再用新 Device Service 地址刷新原设备目录，Session 校验设备身份后更新地址。

## 启动

1. 从 [config.example.yml](config.example.yml) 创建本地配置。将允许网段和发现网卡替换为实际值。网卡配置填本机 IPv4 地址。给 Session 准备由 Guard 信任的服务端证书，证书 SAN 需包含 Guard 使用的地址。给 Guard 准备 Session 信任的客户端证书。计算其叶证书指纹时使用 `openssl x509 -in guard-client.pem -outform DER | sha256sum` 的第一列。
2. 设置 Guard 的 `guard.http.onvif_catalog`。节点 ID、配置的 HTTPS 地址和 Session 上报地址必须一致。若启用了 Guard 节点允许列表，加入该节点并设置 `kind: session-onvif`。
3. 从仓库根运行 `cargo build -p gmv-session-onvif -p gmv-guard-server`。启动已配置的 Guard 后，用 `./target/debug/gmv-session-onvif start -c /absolute/path/onvif.yml` 启动 Session。管理接口 OpenAPI 位于 `/api/v2/onvif/openapi.json`。
4. 用管理员账号登录 Guard，打开现有实验功能开关，进入 ONVIF 页面，选择节点、发现网卡或输入 Device Service 地址，再选择本地凭据引用。查看设备详情，核对 NVR 每个 SourceToken 下的档位，并用“刷新目录”检查修订和可用状态。

```yaml
guard:
  http:
    onvif_catalog:
      ca_certificate: /etc/gmv/tls/onvif-server-ca.pem
      client_certificate: /etc/gmv/tls/guard-client.pem
      client_private_key: /etc/gmv/tls/guard-client-key.pem
      endpoints:
        session-onvif-lab: https://127.0.0.1:9443
```

## 启用实时预览

在 Session 配置中启用 `onvif.live`。在 Stream 配置中加入如下段落。证书 SAN 要覆盖对端配置中使用的地址。分别信任 Guard、Session 和 Stream 使用的客户端 CA，给每个注册节点配置对应客户端叶证书指纹。Session 的 `onvif.client_ca` 必须信任 Guard 与 Stream 客户端证书。广播的节点 ID、监听端口与对端配置必须匹配。将两个节点配置在同一 Guard 调度区域，并让 Stream 可以访问摄像机的 RTSP 地址和端口。

```yaml
server:
  http:
    allowed_origins:
      - https://guard.example.test
  onvif_pull:
    listen: 0.0.0.0:9444
    advertised: https://stream.example.test:9444
    zone: lab
    server_ca: /etc/gmv/tls/session-ca.pem
    certificate: /etc/gmv/tls/stream-server.pem
    private_key: /etc/gmv/tls/stream-server-key.pem
    client_ca: /etc/gmv/tls/session-client-ca.pem
    client_certificate: /etc/gmv/tls/stream-client.pem
    client_private_key: /etc/gmv/tls/stream-client-key.pem
    sessions:
      session-onvif-lab:
        authority: https://session.example.test:9443
        certificate_sha256: REPLACE_WITH_SESSION_CLIENT_LEAF_DER_SHA256
```

在 Guard 的 `guard.http.onvif_catalog.media_origins` 加入浏览器使用的 Stream origin，需与 Stream 的 `server.http.public_url` 一致。HTTPS 页面使用 HTTPS 播放地址。ONVIF 设备管理认证使用凭据引用中的单一模式，RTSP 另行使用 Digest。默认支持 SHA-256 和 `qop=auth`。如设备仅提供 MD5，可为该 Session 显式启用 `allow_legacy_md5`。设备口令保存在 Session 受控凭据目录。

在 ONVIF 页面展开设备，选中通道和档位后点击“实时预览”。相同档位的订阅共享该设备的一个 RTSP 上游，最后一个消费者停止后关闭上游和租约。停止接口的 `device_teardown` 为 `unconfirmed` 时，本地连接已关闭，设备端未确认 TEARDOWN。

历史档位跨源移动需由管理员核对设备配置后，对 `/api/v2/onvif/session-nodes/{node_id}/devices/{device_id}/refresh` 发出 POST。请求同时携带当前 `expected_revision` 与完整的 `confirm_rebinds` 数组。每项填写 `profile_id`、`previous_channel_id`、`new_channel_id`。冲突响应在 `details.changes` 中返回待确认集合的 JSON 字符串。已有的 `confirm_rebind` 字段可用于单项确认，两种字段只能使用一种。

第三方集成选 HTTP 时，通过 `/openapi/v1/onvif/session-nodes/{node_id}/live` 申请订阅。请求使用既有 HMAC 签名和 `X-GMV-Request-ID`，指定设备、通道、档位、目录修订和订阅 UUID。只有持有者可续持、管理输出或释放订阅。

| 操作 | 路径后缀 | 权限 |
|---|---|---|
| 续持输入 | POST `/{subscription_id}/renew` | `streams:preview` |
| 创建 fMP4 输出 | POST `/{subscription_id}/renew`，传 `open_output: true` | `streams:preview` |
| 查询本订阅输出 | GET `/{subscription_id}/outputs` | `streams:read` |
| 关闭输出 | POST `/{subscription_id}/outputs/{output_id}/close` | `streams:write` |
| 释放输入 | POST `/{subscription_id}/stop` | `streams:write` |

调用方须在返回的 `expires_at_ms` 前续持。查询输出不签发新的播放票据。

## 复现验证

从仓库根执行。Rust 联调生成 mTLS 证书，启动 Guard、Session、Stream 和模拟设备。测试用 FFmpeg 需支持 `libx264`、`libx265` 和 `-debug_ts`，可用 `FFMPEG=/path/to/ffmpeg` 指定。浏览器检查使用已安装的 Playwright Chromium。

```bash
cargo test -p gmv-session-onvif -p gmv-protocol
cargo build -p gmv-session-onvif -p gmv-guard-server -p gmv-stream
cargo test -p gmv-session-onvif --test process_smoke onvif_catalog -- --ignored --nocapture
cargo test -p gmv-session-onvif --test process_smoke onvif_mqtt -- --ignored --nocapture
(cd guard/ui && pnpm build)
GMV_ONVIF_ISOLATED=1 GMV_ONVIF_BROWSER=1 GMV_ONVIF_RECOVERY=1 \
  GMV_ONVIF_EXPIRY=1 GMV_ONVIF_B_FRAMES=2 \
  cargo test -p gmv-session-onvif --test process_smoke onvif_live -- --ignored --nocapture
(cd guard/ui && pnpm test:e2e onvif-catalog.spec.ts)
```

`GMV_ONVIF_ISOLATED=1` 通过 Linux 的 `unshare`、`nsenter` 和 `ip` 在独立命名空间中配置 veth，并为模拟设备分配测试网段地址。默认在回环网络运行。使用 `GMV_ONVIF_LEGACY_MD5=1` 可验证显式启用的旧设备兼容策略。

MQTT 联调需要本机 `mosquitto`，测试单独启动 Broker 和 Guard 数据库。通过真实 FLV、fMP4 响应体核对主动释放、自然到期和独立关闭输出，要求被撤权订阅在 5 秒内结束响应。同步验证旧 HLS、LL-HLS 播放列表、初始化片段和分片请求被拒绝，以及另一订阅和共享 RTSP 连接仍然可用。

业务应用选择 MQTT 后，命令 payload 带 `protocol: "onvif"` 与 `session_node_id`。`stream.start` 的 target 为设备 ID，payload 同时填写订阅 UUID、通道、档位和目录修订。后续 `stream.renew`、`stream.output.create/list/close` 和 `stream.release` 使用订阅 UUID 作为 target。创建输出填写 `output_type`，关闭输出填写 `output_id`。按返回的 `expires_at_ms` 续持该订阅。

真机复核请分别连接 Media1 IPC 和 Media2 多通道 NVR，记录型号、固件、发现网卡、认证方式、各通道实际首帧和租约释放结果。删掉一个测试档位后刷新并核对修订，断开设备网络确认目录保留上次可信映射。逐轨校验当前支持获准聚合 URI 下同主机、端口和查询参数的直接子路径。使用其他控制 URI 结构的设备需单独核对互通性。

回退时先停止预览，确认租约已释放，再移除上述实时配置。保留 Session 目录数据库和凭据。

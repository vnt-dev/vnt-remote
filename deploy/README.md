# 自建浏览器远控

在具有公网地址的 Linux 主机使用 Docker Compose。域名指向该主机，开放 TCP 80、443、3478、5349 和 UDP 3478、49160–49259。将域名证书链和私钥以 fullchain.pem 和 privkey.pem 放在 TLS_DIR 指定的目录，授予 Caddy 和 coturn 容器读取权限。浏览器与被控端均需信任该证书，证书续期后重启这两项服务。

在 `deploy` 目录复制 `.env.example` 为 `.env`。填写域名、证书路径和 `TURN_ADDRESS`。使用公网 IP，若服务器经 NAT 映射，填写 `公网IP/内网IP`，并按原端口映射中继范围。用 `openssl rand -hex 32` 生成 `TURN_SECRET`，信令和 coturn 共享该值。

如需向 Sentry 发送信令服务的 Rust panic 报告，在 `.env` 填写项目的客户端 `SENTRY_DSN`。`VNT_SENTRY_MINIDUMPS=1` 会额外启动原生崩溃报告进程并上传可能含会话内存的转储，默认关闭。更改配置后按下方对应的部署方式重新创建信令容器。

## 使用 0.4.2 交付包

Linux x86_64 主机可直接使用压缩包中的 `vnt-signal` 和 `web/dist`。在解压根目录校验文件后进入 `deploy`。首次部署需要获取 Debian、Caddy 和 coturn 运行镜像。后续更新使用同一组 Compose 文件，沿用原 `.env` 和项目名以保留登记数据。

```sh
sha256sum --check --quiet SHA256SUMS
cd deploy
docker compose -f compose.yaml -f compose.bundle.yaml config --quiet
docker compose -f compose.yaml -f compose.bundle.yaml up -d --build
docker compose -f compose.yaml -f compose.bundle.yaml ps
```

## 单独运行信令程序

在 Linux x86_64 上用 `unzip` 解压交付包后，从解压根目录运行以下命令。部分解压工具会丢弃执行位，校验文件后可用 `chmod u+x vnt-signal` 恢复。服务默认监听 `127.0.0.1:8787`，设备登记保存在当前目录的 `signal.db`。可通过 `LISTEN` 和 `DATABASE` 指定监听地址和数据库路径。

```sh
sha256sum --check --quiet SHA256SUMS
./vnt-signal
```

## 从源码构建

在仓库的 `deploy` 目录执行以下命令。此路径会编译 Rust 信令程序、键盘映射 Wasm 和 Web 主控。

```sh
docker compose config --quiet
docker compose up -d --build
docker compose ps
```

## 连接与重启

在被控端「网页访问」填写同一 HTTPS 源地址，保存并开启共享。浏览器打开该地址，输入设备码及访问密码，或使用被控生成的一次性邀请。浏览器从信令取得短期 ICE 凭据。SQLite 登记及邀请兑换记录保存在 registrations 卷中。`docker compose restart signal` 保留这些记录，信令容器通过 init 进程转发停止信号。

本地联调可先在仓库根目录运行 cargo run --locked -p vnt-signal，然后在 web 目录运行 npm ci 和 npm run dev。安装 Rust wasm32-unknown-unknown 目标及与 Cargo.lock 一致的 wasm-bindgen-cli 0.2.129。被控端填入 Vite 输出的 http://localhost 地址，Vite 代理 /ws 到本机 8787 端口。

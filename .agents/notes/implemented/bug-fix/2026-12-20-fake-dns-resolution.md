# Agent Note: 拒绝代理 Fake-IP 并回退可信解析

Status: implemented

## Problem

macOS 上的代理 Fake-IP 模式会把正常域名解析成 RFC 2544 保留网段：IPv4 `198.18.0.0/15` 和 IPv6 `2001:2::/48`。VNT 原先直接把这些地址交给服务端连接器，导致 IPv6 超时、伪 IPv4 连接后 EOF，并放大服务端重连抖动。仅把服务器地址手工改成 IP 不能覆盖其他使用域名的配置。

## Decision

`dns_query_all` 在系统 DNS、自定义 DNS 和 IP 字面量路径统一过滤 RFC 2544 benchmark 网段；字面量本身属于该网段时立即报错，避免向伪地址发起连接。域名结果全部被过滤时，按顺序通过固定地址连接 `dns.google`（8.8.8.8）和 `cloudflare-dns.com`（1.1.1.1）的 DNS-over-HTTPS，保留原域名作为后续 TLS SNI；可信查询失败才返回带原因的错误。

回退只在检测到 Fake-IP 时触发，不替换正常系统解析，也不修改系统 DNS、代理设置或服务端配置。解析响应仍经过同一 Fake-IP 过滤器，不能让可信服务把保留网段重新带入连接候选。

## Alternatives considered

- 只返回 Fake-IP 错误：能阻止连接伪地址，但域名配置会直接失去重连能力，用户必须手工填写当前真实 IP。
- 修改 macOS 或代理的 DNS/TUN 设置：能绕开当前机器的问题，却会改变用户的全局网络策略，其他应用也会受到影响。
- 固定写入 `p2ptransit.zktecoiot.com` 的真实 IP：短期可用，但无法处理地址变更，也会把产品逻辑绑定到单一服务端。

## Testing

新增 Fake-IP 边界、伪地址字面量拒绝和 DoH JSON 解析过滤测试。`cargo test --locked -p vnt-core --lib dns_query` 通过（5 passed）；`cargo fmt --all -- --check` 通过。真实 DoH 端点在当前网络返回 `54.222.195.97`，与现场服务端地址一致。

## Consequences

代理 Fake-IP 不再进入 TCP/TLS/P2P 候选，域名配置在当前网络仍可自动恢复；正常 DNS 的延迟和结果不变。可信 DoH 需要出站 HTTPS，若网络同时阻断两个端点，连接会快速失败并保留可诊断错误，用户仍可使用显式真实 IP。该修复不替代“同一设备只运行一个 VNT 实例”的运行约束；重复 beta 进程仍会让服务端互踢。

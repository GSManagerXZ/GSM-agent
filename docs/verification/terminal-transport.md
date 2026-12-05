# 终端日志着色与节点管理明文选项验收

2026-12-05，Agent、安装器和调试客户端版本均为 `0.1.0`。主仓基线 `bb690af`，Agent 基线 `6b9b334`。Windows 与 Linux 均为 x86_64，分别使用 Rust 1.94.0、1.99.0 构建。从同一工作树快照进入开发菜单 `2 → 1 → n`，只打包、不应用开发更新。源码快照 SHA-256 为 `99ce92e24987a1c4607eaf1437128112da02b3803c5defebb983bd5fa4c27bcd`；与最终源码的安装器差异仅格式化和补加单测。测试时不传测试参数、不改安装器定义的服务名、不预置节点凭据。操作参见[安装与节点连接说明](../user/installation.md)。

| 平台 | 正式产物 | 字节数 | SHA-256 |
| --- | --- | ---: | --- |
| Windows | [安装入口](../../.gsm-dev/delivery/transport-and-logs-20261205/windows-x86_64/gsm-setup.exe) | 1,467,904 | `dc69d113bfb06e63769fca56c51d8a80fd4308a014fad26fdd7138b6907993b2` |
| Windows | [完整 ZIP 包](../../.gsm-dev/delivery/transport-and-logs-20261205/windows-x86_64/gsm-agent-windows-x86_64.zip) | 7,295,772 | `666f42ce03729aa74475af9428f7741b19deba30f9bc5481ded95d4bfd3b130e` |
| Linux | [安装入口](../../.gsm-dev/delivery/transport-and-logs-20261205/linux-x86_64/gsm-setup.sh) | 970,797 | `800574aa3793cbaf210942fa28ba92d2f87d478b4ff17cc0038891f308447f55` |
| Linux | [完整 TAR.GZ 包](../../.gsm-dev/delivery/transport-and-logs-20261205/linux-x86_64/gsm-agent-linux-x86_64.tar.gz) | 9,623,093 | `2be24ea50e9349d6a5631db7ec55eb580f7e4940cbe5ee16be8fcda7ac46c28d` |

这四个产物保存在交付目录，不进入 Git。测试用了相同字节的入口和压缩包，未手工解压作为安装步骤；Linux 产物取回后再次比对摘要。

## Windows

- 在当前普通用户的隔离目录中通过真实 Windows 控制台（ConPTY）直接打开正式 EXE，不传参数。选 `7 → 1` 指定试验目录、`7 → 2` 仅将端口改为 `39347` 并保持 HTTPS，随后 `4 → 回车 → y` 安装完整包。读取真实健康回执，节点 `cf64e5bf50ac10f323401eb8223803da`，初始 boot `c3813ffc-7f77-4f4c-88e6-15485a5ca250`，接入为 HTTPS 并有指纹。安装后的调试客户端在 Edge 标准模式实际回显 `Windows TLS browser`（请求 `r-d276be38-bfbb-44ff-8910-2a0c568e0d7a`）。
- 重开正式入口选择 `7 → 2 → 2`，保留绑定和端口，接入地址由监听地址生成，确认后只需重启节点。真实健康回执保持节点 ID，新 boot `06616e7d-0f22-4952-a465-15f02b619137`；接入地址改为 HTTP，省略指纹。调试客户端读取新接入信息后，Edge 实际回显 `Windows h2c browser`（请求 `r-2f849047-0323-4381-b2d6-a7ff7e7ba821`）。
- 调用 `2 → 2` 停机后改回 HTTPS；没有自行启动。选 `2 → 1` 启动后，HTTPS 接入和指纹恢复，仍是同一节点，boot `d7755ddf-05e2-4be2-bf8a-f646da86b9b4`，真实回显 `win-tls-restored` 成功。

## Linux 与跨机连接

- 在 `192.168.10.66:/root/Code/GSManager4` 为本轮创建独立 Ubuntu 24.04/systemd 客体；宿主的产品服务未启用或改写。在客体真实终端用正式脚本首装，监听保持默认 `127.0.0.1:4941` / HTTPS。安装后的 Agent 是客体实际 systemd 服务，回显 `linux-https-initial`、节点 `9b12db812a8ab9a1c57292492f27cfcf`、boot `b6b8b7b7-ffb0-4fdc-a7d7-0a70f45a439a`。第一次客体的 `/tmp` 被挂载为 `noexec`，脚本正确报告不能执行；以允许执行的独立客体 `/tmp` 重跑，发行产物字节不变。管理员直接调用 Linux Agent CLI 被私有状态校验拒绝；随后以安装器创建的服务账户执行检查，没有改变目录权限。
- 从菜单将拟配置改为 HTTP、监听 `0.0.0.0:39341` 并公布客户端可达的测试机地址。首次答 `n`，启动标识和 PID 均不变；再次答 `y` 后实际使用 h2c、接入文件无证书指纹，ID 不变、boot `b7399a89-1539-4d43-8e34-d7cb44287c25`。
- Windows 客户端在真实 Edge 中手填 Linux 的非回环 `http://` 地址，不填指纹，看到明文风险提示。错误令牌得 `UNAUTHENTICATED` 且节点不登记；尝试以 `https://` 连接该明文监听器时收到 TLS 错误，未退回明文。正确填表后原 Windows 请求目标不变，手动切 Linux，再从标准模式回显 `Linux h2c over LAN`（请求 `r-1e4f56af-8ba7-45b9-b28f-b2c4df98b1aa`），从高级模式实际获得 `GetNodeInfo · OK` 和上述 Linux boot。跨机请求未借 SSH 转发或 TLS 反代。
- 用同一菜单和端口切回 HTTPS：证书指纹与原 HTTPS 相同，令牌、节点 ID 保留，boot `cb1e1e5d-e146-4347-bf52-6e1127660550`，HTTPS 回显 `linux-https-restored` 成功。另用同一最终安装入口安装现成的旧 R1 离线包；旧二进制无法识别 `--plaintext`，变更明确失败，菜单恢复原 HTTPS，实际校验同一节点和旧构建重新可用。

## 日志和回归

- 两端用真实开发菜单 `3 → 2` 跟随隔离目录内的五级测试归档，实测终端产生 `TRACE=90`、`DEBUG=36`、`INFO=32`、`WARN=33`、`ERROR=31` 的 ANSI 颜色，只装饰级别。设置 `NO_COLOR=1` 后五级不着色，查看前后归档摘要一致。另用正式包的 Agent 在各平台真实前台终端启动全新明文状态，实际 `INFO`、`WARN` 着色，退出正常；归档以及经 systemd 重定向到 Journal 的日志无 ANSI，状态内未生成证书，也没有发布指纹。
- Windows 全工作区测试 58 通过、2 个有专门入口的夹具忽略；Linux 全工作区 56 通过、1 个同类夹具忽略。Windows 格式检查、Clippy 拒绝警告、改动网页的 ES 模块语法检查通过。传输测试还覆盖已有自签证书正常校验、错误指纹、明文地址携带指纹即拒绝、明文客户端无法在 TLS 监听器完成 RPC、接受合法 IPv6 地址并拒绝越界端口。

## 清理

- Windows 从同一 EXE 完整卸载了隔离 Agent，并关闭本轮调试客户端与 Edge 会话。核对测试进程、安装登记、凭据、临时目录及监听端口均已移除。
- Linux 分别卸载新版和旧包测试节点；销毁本轮专用客体和镜像，删除测试端口映射与独立工作目录。宿主原产品单元仍未运行，未修改宿主安装或对共享缓存执行清理。仅保留已核对的发行物、说明和本记录。未涉及正式 Panel、Runner 或浏览器文件直传。

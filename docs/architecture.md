# 大 QMT 交易链现状

Rust `qmtcli-rs` 通过大 QMT 策略内的 Python 桥接提交普通限价委托和撤单。券商算法任务是交给券商拆单的父任务，不是普通委托。VWAP／TWAP、规则拆单和随机量的提交端点默认关闭，已做隔离测试，尚未做券商仿真验收。

本文描述 `de9f73f` 加本地桥接护栏改动的源码，不代表券商客户端里正在运行的版本。本机按大 QMT 路径使用，MiniQMT 不作为回退。通达信是另一个客户端，不参与这条链路。领域术语见 [GLOSSARY.md](../GLOSSARY.md)。

## 调用与边界

```mermaid
flowchart LR
    Scan[Python 趋势筛选] --> Market[桥接行情读取]
    Caller[Python CLI / RPC / JSONL / Python 函数] --> Guard[桥接委托与撤单]
    SDKCaller[已配对的本机 SDK 调用方] --> Catalog[桥接通用 SDK 接口]
    Market --> Host[大 QMT 策略中的 SDK]
    Guard --> Host
    Catalog --> Host
    Host --> Broker[券商 / 资金账号]
    Rust[qmtcli-rs] --> Cache[大 QMT 公式服务 / 公开缓存]
    Rust --> Guard
    Rust --> Mini[MiniQMT native / 只读行情及账号]
```

图中三个桥接入口均走本机 HTTP，由大 QMT 策略进程接管。桥接实例绑定一个资金账号，读取与写入均使用桥接密钥。Python 的公开 MCP 工具不暴露下单、撤单或 `trade_call`。Python 自有 CLI/RPC 中通向 `XtQuantTrader` 的 `trade_call` 是另一条 MiniQMT 路径，不受大 QMT 桥接护栏保护。

| 要看什么 | 源码入口 | 要读的逻辑 |
| --- | --- | --- |
| 谁发起普通委托 | [cli.py](../src/qmtcli/cli.py)、[daqmt_market.py](../src/qmtcli/daqmt_market.py) | `_handle_order_command` 与 `_handle_rpc_data` 最终走 `place_order` 或 `cancel_order`。无需启动 CLI 的 Python 调用方可直接用这两个函数，仍经过同一桥接。 |
| MCP 暴露哪些操作 | [mcp_server.py](../src/qmtcli/mcp_server.py) | `_is_excluded` 排除交易写工具。 |
| 普通委托在哪里校验 | [daqmt_server.py](../bridge/daqmt_server.py) | `BaseHandler.prepare`、`_order_guard`、`_PlaceOrderMixin._do_order`、`_confirm_order` 和 `CancelByIdHandler`。 |
| 大 QMT 暴露哪些算法任务接口 | [daqmt_api.py](../bridge/daqmt_api.py)、[catalog.json](../bridge/catalog.json) | 先看 `Service.authorize`，再看目录里的 `global.get_trade_detail_data`、`callback.task_callback` 和任务控制条目。目录登记不等于实机可调用。 |
| 筛选是否会触发交易 | [bridge_scan.py](../scripts/bridge_scan.py) | `main` 只读 `/api/market/tick` 和 `/api/market/bars`，用前复权日线筛选并生成报告。代码没有把名单传给委托入口。 |
| Rust 能不能接管 | [Rust 命令表](../rust/qmtcli/src/lib.rs)、[Rust README](../rust/README.md) | `daqmt` 通过策略桥读写；`formula` 只读未复权日线，缓存新鲜度未知，不能直接替代筛选行情源。 |

## 普通委托和撤单

专用买卖端点只接 `prType=11` 的限价委托，实盘提交要求 `passorder_form=full`。桥接在调用 `passorder` 前核对金额上限（配置非零时）、股数规则、涨跌停价和价格档位。读不到关键合约字段时不提交。预览走同样的委托校验，但不预留幂等键，也不调用 `passorder`。桥级 `dry_run` 还会禁止撤单和通用 SDK 的交易写入；单笔预览不是全局开关。

| 分支 | 桥接响应 | 调用方可据此判断什么 |
| --- | --- | --- |
| 本地校验拒绝 | `400` | 委托未发送；如已预留幂等键，桥接会释放。 |
| 委托簿唯一匹配幂等键、证券、方向、价格和数量，且有系统委托号 | `202 submitted` | 已读到对应委托，不代表成交。 |
| 已确认的幂等键再次提交 | 同条款 `200 duplicate`，不同条款 `409 conflict` | 桥接不再调用 `passorder`。 |
| SDK 异常或委托簿不能确认；重复提交待定的键 | 首次 `502 unknown`，重复 `409 unknown`，均有 `retry_safe: false` | 不能据此判断券商是否收到。先核对委托和成交，不自动重试。 |
| 按系统委托号撤单 | SDK 返回 `True` 才报 `cancel_requested` | 撤单信号已发出，不代表已撤。最终状态看委托簿。 |

幂等键 `user_order_id` 只在当前桥接进程中去重，重启不会保留。它不是 RPC 请求的 `id`，不是系统委托号，也不是券商算法任务号。调用方不能靠更换键或重启来消除未知结果。

## 券商算法任务

- **创建。** 通用 `/api/call` 仍拒绝两种算法提交函数。默认关闭的 `/api/order/smart` 调用 `smart_algo_passorder`，默认关闭的 `/api/order/split` 调用 `algo_passorder`，由桥固定规则拆单或随机量参数包。算法请求不能回退为普通委托。
- **读取。** 通用接口暴露带资金账号绑定的 `get_trade_detail_data`，SDK 目录列出 `TASK` 数据类型和 `task_callback`。空结果只表示本次没有读到记录，不能证明任务从未被券商接受。
- **控制。** `cancel_task`、`pause_task` 和 `resume_task` 与创建是不同入口。它们不在创建拒绝名单里，需通过通用接口的账号、策略模式和交易开关检查；桥级预览拒绝调用。代码里有路由，不代表本机券商已授权或已验收。

普通委托的确认不适用于算法任务。桥在算法 SDK 调用前持久化请求键；只在读到唯一对应任务时返回 `task_observed`，不是券商受理回执。实机的任务备注和子委托归属仍待验证。

## 本地源码与实机

[桥接部署说明](../bridge/README.md) 和 [`bootstrap.py`](../src/qmtcli/bootstrap.py) 解释了源码、安装副本和运行进程的区别。大 QMT 加载安装目录的 `大QMT.py`，启动时核对 `connection.json` 中五个部署资产的摘要。仓库改动不会热更新策略；磁盘副本一致，也不等于运行中的策略已经更新。

离线验证入口是 [桥接委托护栏测试](../tests/test_daqmt_server_guards.py) 和 [桥接 SDK 接口测试](../tests/test_daqmt_api.py)。前者覆盖预览、唯一匹配、重复/未知结果和撤单回执，后者覆盖桥级预览对通用任务控制的拒绝。实机只读验收入口是 `qmtcli doctor --accept`，实现见 [`daqmt_market.acceptance`](../src/qmtcli/daqmt_market.py)。它核对运行桥接摘要，并以预览检查委托护栏，不能证明算法下单权限或真实成交。

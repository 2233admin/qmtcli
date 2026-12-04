# Rust QMTCLI：双核心 workspace

当前版本 0.3.0：新增大 QMT 公开数据读取；行情及账户查询可通过 CLI/RPC/JSONL 调用，支持常驻会话。
账户 IPC 和隔离 DLL worker 已实现并通过自有合成服务验证；真实账户接入尚待验收。
尚不能完整替代 Python QMTCLI 或 xtquant。

```text
qmtcli-rs（统一 agent 入口）
 ├─ qmt-quote：版本校验、TCP/BSON/CRC、心跳、保留行情会话
 └─ qmt-trade：账户 IPC、回包关联/分片、四项查询 → 同一 exe 的隔离 DLL worker
```

两个核心互不依赖。旧 `experiments/native-quote-rs` 只保留 CLI/benchmark
适配器，依赖同一份 qmt-quote；没有第二份行情协议实现。Cargo.lock 在仓库根。
Python 入口保留，可作为对照和回退。MCP、批量历史下载、订阅和竞价专用数据暂不在 Rust 能力中。

## 大 QMT 公开数据读取

使用已安装客户端的正常公式 RPC（`qmt_api` 同一路径），无 Python/xtquant
运行时依赖。启动大 QMT 并正常登录后，将安装根目录传入 `path`；首版匹配
已验收的 FormulaLib/net 文件指纹，其他版本会返回明确错误。

```powershell
Get-Content -Encoding UTF8 .\examples\rust-big-qmt-public.jsonl | .\dist\rust\qmtcli-rs.exe server
```

或启动一次 `qmtcli-rs.exe server`，逐行发送：

```json
{"id":1,"command":"instrument-detail","backend":"formula","path":"D:\\DFZQxtqmt_client_real_win64","symbols":["000001.SZ"]}
{"id":2,"command":"daily-bars","backend":"formula","path":"D:\\DFZQxtqmt_client_real_win64","symbols":["000001.SZ","600000.SH"],"count":2}
{"id":3,"command":"full-tick","backend":"formula","path":"D:\\DFZQxtqmt_client_real_win64","symbols":["000001.SZ","600000.SH"]}
```

`instrument-detail` 一次一个代码，返回证券资料的原始字段；`daily-bars` 返回
最近 count 个日线的 open/high/low/close/volume/amount，未复权，count 默认 2、
范围 1–1000；`full-tick` 返回每个代码的一个缓存快照，保留盘口等原始数值字段。
成交量/金额单位沿用客户端字段，不做单位换算。代码仅接受 CODE.SH/SZ/BJ，
最多 100 个且不重复；并非所有代码都有数据。时间区间、自选字段、其他周期和
下载参数尚未实现，传入会报错，避免忽略参数后返回错误范围的数据。

成功包的 `data` 为 `{meta, data}`：meta 包含 `source:"client-cache"`、
`realtime:false`、`freshness:"unknown"` 和 `retrieved_at_unix_ms`（本机取回时间）；
行情 `data` 按代码映射到 `[{time,fields}]`。`time` 是服务返回的数据时间，
日线为 YYYYMMDD，快照为 YYYYMMDD HH:MM:SS。取回时间不代表行情更新时间。
当前客户端实测日线最新 20260803、快照 20260521，不能当作今日实时数据。
合法空缓存返回空数组；错误、缺失证券或部分回报不会伪造成成功数据。

默认读取安装目录 `config/formulaserver/formulaserver.ini` 的 `[server_formula]`
address 端口，连接目的地固定 127.0.0.1。`doctor` 配 `backend:formula` 可校验
文件及配置而不连接。`timeout` 默认 5 秒、范围 0.1–60 秒；单次网络操作使用
总期限，最大回复 4 MiB，仅支持已验证的明文 BSON 完整回复。压缩、流式回复、
未知帧和服务拒绝均报错并关闭连接。连续同 path/timeout 请求复用连接；
输入校验错误不丢弃健康连接，连接失败后下一条请求重连，不重放失败请求。
EOF 关闭本进程拥有的连接，不关闭 QMT。

实际入口验收可运行（脚本只发上述公开读取请求）：

```powershell
python .\experiments\accept_big_qmt_public.py --exe .\dist\rust\qmtcli-rs.exe --path D:\DFZQxtqmt_client_real_win64 --receipt .\dist\rust\big-qmt-public-acceptance.json
```

## 大 QMT 限价买卖

用下面的命令预览限价买卖，不会提交委托：

```powershell
qmtcli-rs account buy-preview 000001.SZ 100 10.00 preview-1
qmtcli-rs account sell-preview 000001.SZ 100 10.00 preview-2
```

参数依次是股票代码、股数、限价和本次请求编号。命令复用 `account asset` 的连接配置；
可在末尾加 `--config FILE`。这两个命令没有正式提交模式。

通过 `qmtcli-rs rpc` 或 `qmtcli-rs server` 提交 JSON。`config` 指向既有桥接的
`connection.json`，它保存绑定账户和密钥；请求里不传这两个值。
下面只做预览，不会提交委托。卖出把 `command` 换成 `sell`。

```json
{"command":"buy","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","stock":"000001.SZ","volume":100,"price":10.0,"user_order_id":"preview-1","dry_run":true}
```

桥的 `/api/health` 必须报告 `limit_order_contract:"v1"`，旧策略需部署并重启。
预览走 `PUT /api/order/buy|sell`，桥强制预览，正常结果为 `status:"dry_run"`；
Rust 不降级到 `POST`。正式委托必须由调用方确认，再显式传 `dry_run:false`；
桥仍负责限价、每板股数、金额上限和去重。`submitted` 是委托簿回执，不代表成交。
`unknown` 带 `retry_safe:false`；先对账，再决定怎么处理，不自动重发。
Python wheel `BigQmt` 和 MiniQMT 原生账户后端仍是只读。

## 大 QMT 查资金、查持仓

`backend:"daqmt"` 用同一个桥接配置：`asset` 返回 `account_id`、`cash`、`total_asset`，
`positions` 返回按 `CODE.MARKET` 索引的持仓字典。两者各发一次只读 GET，不做委托对账；
要含在途数量的对账口径请用 `rebalance`。

```json
{"command":"asset","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"}
{"command":"positions","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"}
```

命令行等价写法是 `qmtcli-rs account asset` 和 `qmtcli-rs account positions`，
省略 `--config` 时读 `%LOCALAPPDATA%\QmtCli\daqmt\connection.json`。文件缺失直接报错，
不换账户、不换路径。MiniQMT 的 `backend:"native"` 及参数不变。

## 大 QMT 查委托、查成交、撤单

```powershell
qmtcli-rs account orders
qmtcli-rs account trades
qmtcli-rs account orders --cancelable-only
```

命令行成功响应的 `data` 是 `{"orders":[...]}` 或 `{"trades":[...]}`；Rust RPC 的 `data` 仍是裸数组。
当天无记录时数组为空。`--cancelable-only` 只筛选，不发送撤单请求。

撤单也可以只预览。把 `SYSTEM_ORDER_ID` 换成委托查询返回的 `order_id`：

```powershell
qmtcli-rs account cancel-preview SYSTEM_ORDER_ID
```

命令只检查该委托当前是否可撤，不发撤单请求；可在末尾加 `--config FILE`。

Rust RPC 的 `backend:"daqmt"` 使用同一桥接配置，`orders` 和 `trades` 的 `data` 是当天数组。
`orders` 可用 `cancelable_only:true` 筛选当前可撤的委托。MiniQMT 的
`backend:"native"` 及参数不变。

```json
{"command":"orders","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","cancelable_only":true}
{"command":"trades","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"}
{"command":"cancel","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","order_id":"SYSTEM_ORDER_ID","dry_run":true}
```

撤单使用委托查询返回的 `order_id`，不要用下单时的 `user_order_id`。
`dry_run:true` 只查询并精确匹配一笔可撤委托，不发撤单请求；匹配不到或匹配多笔
都报错。预览结果只反映查询当时的状态，不保证下一刻仍可撤。
正式撤单必须由调用方确认，再显式传 `dry_run:false`。`cancel_requested`
只表示撤单请求已发出；最终是否撤成要再查 `orders`。结果未知时不自动重试。

## 大 QMT 智能下单预览

`smart-order-preview` 只预览单只股票的 `VWAP` 或 `TWAP` 限价方案，
没有正式提交模式。

```json
{"command":"smart-order-preview","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","side":"buy","algorithm":"VWAP","stock":"000001.SZ","volume":100,"price":10.0,"user_order_id":"algo-preview-1","start_time":"10:00:00","end_time":"10:30:00","participation_pct":20,"min_order_amount":0}
```

时段使用上海本地时钟，格式为 `HH:MM:SS`，起止在同一天、且起点早于终点。
预览不指定日期，不判断当天是否为交易日。`participation_pct` 用百分数输入：
`20` 代表 20%，预览的 QMT 参数为 `0.2`。

Rust 从当前桥读取所选算法参数并核对量比和单笔最小金额，再走普通限价单的强制
预览，检查股数、价格和金额限制。不调用 `smart_algo_passorder`，不创建任务。
`submitted:false` 不代表券商验单通过；预览不确认交易权限、资金和持仓，也不预测拆单。

## 大 QMT 智能下单提交

`smart-order` 使用与 `smart-order-preview` 相同的下单参数，必须显式传
`dry_run:false`。它只支持单只股票的限价 VWAP／TWAP。旧桥、未开启智能交易的桥、
全局预览模式以及没有正数金额上限的桥都不能接收提交。部署不会自动开启此功能。

智能、规则拆单和随机量提交都要求新版桥。桥按北京时间用同一份交易日历核对证券
所属交易所，调用 QMT 前再查一次。目前只覆盖 2026 年沪深交易所。休市、超出
覆盖范围或日历未正确安装时，桥拒绝提交；三个预览命令不受影响。

`task_observed` 只表示桥读到了唯一匹配的任务；看 `task_status_code` 区分等待、
执行、打回等状态，不代表券商接受委托或成交。结果 `unknown` 时，不要重试、换键
重发或退化成普通单；先查询 `algo-tasks`、`orders`、`trades`。智能提交键在策略
重启后仍受保护，见[桥接说明](../bridge/README.md#smart-vwaptwap-submission)。

这条链路目前仅用隔离 SDK 验证。需要在获授权的模拟环境确认券商权限、`smart_algo_passorder`
重载以及任务备注和字段的回读，才能在实机启用。

## 大 QMT 算法页规则拆单预览

`algo-order-preview` 对应下单面板的「算法」页，不是 `smart-order-preview` 的 VWAP/TWAP。
它预览单只股票按对手价、目标量、双向百分比波动区间的规则，触价固定关闭。

```json
{"command":"algo-order-preview","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","side":"buy","stock":"000001.SZ","volume":100,"reference_price":12.34,"user_order_id":"rules-preview-1","premium_pct":0,"base_volume_pct":10,"interval_seconds":60,"price_band_pct":5}
```

三个百分比按页面数值输入：`10` 代表 10%，返回的 `user_order_param` 将其写为 `0.1`。
`interval_seconds` 以秒计。`reference_price` 只用于普通限价单的强制预览，检查总股数、
价格和金额上限，不读取或承诺对手价，不计算子单。`user_order_id` 不是 QMT 任务号。
本命令没有正式提交模式，不调用 `algo_passorder`；`submitted:false` 不代表 QMT
接受了算法参数或验证了资金、持仓和交易权限。
预览可以同时加上 `max_orders` 和 `duration_seconds`，以便核对准备提交的
最大委托次数和有效秒数。

## 大 QMT 随机量预览

`random-order-preview` 对应「随机量」模式。当前支持单只股票、指定限价、
按比例的双向波动区间和固定有效时长。

```json
{"command":"random-order-preview","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","side":"buy","stock":"000001.SZ","volume":1000,"price":12.34,"user_order_id":"random-preview-1","min_child_shares":100,"max_child_shares":300,"interval_seconds":60,"max_orders":10,"duration_seconds":1800,"price_band_pct":5}
```

单笔上下限以股为单位（1–1,000,000 股），下限不能超过上限或目标总量。
间隔为 10–86,400 秒，最多 1–9,999 笔，有效时长为 1–86,400 秒。
`price_band_pct:5` 映射为 QMT 的 `PriceRangeRate:0.05`。
参数范围参照安装版 `config/dbfAlgoParamParser.lua` 的 `OTP_RANDVOLUME`，
SDK 字段参照[迅投 `algo_passorder` 文档](https://dict.thinktrader.net/innerApi/trading_function.html#algo-passorder-算法下单-拆单-函数)。

返回 `user_order_param` 的参数草稿，并用强制预览检查总股数和限价。
命令不创建任务，不计算随机拆单结果，也不验证每笔子单的取整或尾单处理。

## 大 QMT 规则拆单和随机量提交

`algo-order` 使用规则拆单预览的参数，并要求 `max_orders`、`duration_seconds`。
`random-order` 使用随机量预览的参数。两个提交命令都要求显式传 `dry_run:false`，
都走独立、默认关闭的桥接开关。规则模式取对手价，`reference_price` 不会成为
子单限价；随机量使用指定限价，关闭超价。

桥按当日涨停价乘目标总股数检查金额上限，并要求任务在同一段连续竞价时段内结束。
`task_observed` 只表示读到唯一对应的任务，还要看状态码；`unknown` 不得自动重发，
更不能换编号重发。参见[桥接安全规则](../bridge/README.md#rule-and-random-volume-submission)。
这两种提交只做了隔离验收，券商仿真环境仍需核对任务回读和拆单行为。

## 查询大 QMT 算法任务

`algo-tasks` 只读取已绑定股票账号的任务簿，不创建、暂停或撤销任务。

```json
{"command":"algo-tasks","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json"}
```

返回任务号（十进制字符串）、备注、证券代码、总量、已成交量和 QMT 状态码。
查询失败会报错，不会返回空列表。`remark` 是 QMT 返回的备注，可能为空；
不能把它当作已证实与下单请求的 `user_order_id` 一一对应的字段。

| 面板方式 | Rust 接入状态 |
| --- | --- |
| 普通限价 | `buy` / `sell` 已有提交和预览入口。 |
| 算法拆单 | `algo-order-preview` 可预览；`algo-order` 默认关闭，隔离链路已接通。 |
| 随机量 | `random-order-preview` 可预览限价；`random-order` 默认关闭，隔离链路已接通。 |
| 智能 VWAP/TWAP | `smart-order-preview` 可预览；`smart-order` 默认关闭，隔离链路已接通。 |

## 大 QMT 自选组与股票篮子

以下请求使用 `qmtcli-rs rpc` 或 JSONL `server`，都带 `backend:"daqmt"` 和显式的
`config` 路径。`watchlist-groups` 列出「我的」直接子组；`watchlist-stocks` 按
`name` 读成分。`watchlist-create` 新建空组；`watchlist-add` 和 `watchlist-remove`
用 `name` 和单个 `stock` 修改成分。接口不删除整组，也不修改其他目录。

`basket-get` 按 `name` 读取 QMT 的交易篮子；QMT 返回空对象时结果为 `null`。
`basket-save` 保存同名篮子的**完整**内容，逐条核对回读：

```json
{"command":"basket-save","backend":"daqmt","config":"D:\\QmtCli\\daqmt\\connection.json","apply":true,"name":"研究篮子","legs":[{"stock":"600000.SH","side":"buy","volume":100,"weight":0.25}]}
```

配置写入需要请求的 `apply:true` 和桥的 `data_write_enabled:true`，不需要开启
交易权限。写入未确认时先读回，不自动重试。保存操作不创建订单，也不保证 QMT
重启后仍保留篮子。

`basket-preview` 接收相同形式的 `legs`，但每条用 `price`（显式限价）替代
`weight`，不传 `name` 或 `apply`。它只调用强制预览，逐条返回估算金额和错误，
不会保存、提交或用权重自动算股数。全部通过只表示单笔价格、股数和金额检查通过，
不表示整篮资金、持仓、成交或券商权限已核实。没有篮子提交命令。

要从目标权重和实际持仓自动计算整组买卖股数，用
[`qmtcli-rs rebalance JOB STATE_DIR`](../docs/rebalance.md)。
它只生成并保存调仓预览，不改写大 QMT 的股票篮子。

## 从 Python 读取大 QMT

`qmtcli-rs` 的 Python 扩展是独立 wheel。它不替换 `qmtcli` Python 包，也不启动
CLI 子进程。Windows x64 上使用普通 CPython 3.11 或以上版本。

在仓库根目录构建并安装到当前 Python 环境：

```powershell
uvx --from maturin==1.12.6 maturin build --release --locked --manifest-path rust/qmt-python/Cargo.toml -i (uv python find 3.11) --out target/qmt-python-wheels
uv pip install target/qmt-python-wheels/qmtcli_rs-0.3.0-cp311-abi3-win_amd64.whl
```

```python
from qmtcli_rs import BigQmt

qmt = BigQmt(r"D:\DFZQxtqmt_client_real_win64", timeout=5.0)
info = qmt.instrument_detail("000001.SZ")
bars = qmt.daily_bars(["000001.SZ"], count=2)
tick = qmt.full_tick(["000001.SZ"])
```

三个方法返回 Python 字典，保留公式服务的 `meta` 与 `data`。行情是客户端缓存，
不保证实时，日线未复权。方法首次读取时打开连接，同实例复用连接；失败的查询不重放，
下一次读取重新连接。查询校验不通过时报 `ValueError`，文件和网络错误报 `OSError`
或其子类，协议错误报 `RuntimeError`。调用需要大 QMT 的公式服务在运行。

扩展没有资金账号、下单、撤单、策略回调或通用 SDK 入口。验证 wheel 不需要启动大 QMT：

```powershell
uv run --no-project --isolated --python 3.11 --with pytest --with ./target/qmt-python-wheels/qmtcli_rs-0.3.0-cp311-abi3-win_amd64.whl pytest -q rust/qmt-python/tests
```

## 构建和启动

Windows x64，在仓库根目录执行：

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu build --release --locked -p qmtcli-rs
.\target\release\qmtcli-rs.exe capabilities
.\target\release\qmtcli-rs.exe schema
.\target\release\qmtcli-rs.exe examples
.\target\release\qmtcli-rs.exe server
```

构建和执行都不需要 Python。运行要求匹配的已安装 QMT，服务已启动；
`backend:native` 是 MiniQMT 接入，`backend:formula` 是上述大 QMT 公开读取。
`backend:daqmt` 通过大 QMT 策略桥查委托、成交及处理限价买卖、按单撤单。
`capabilities/schema/examples/status` 不要求 QMT 存在，也不会加载账户 DLL。
status 的连接字段表示当前进程拥有的会话，不证明柜台登录或实时行情可用。

## agent 输入输出

server 每行接收一个 JSON 请求，每行输出一个结果；短调用可使用
`qmtcli-rs rpc '<JSON>'` 或把一个 JSON 对象送入 `qmtcli-rs rpc` 的 stdin。
复用连接应启动一次 server，持续交换 JSONL，最后关闭 stdin。

```json
{"id":1,"command":"full_tick","backend":"native","path":"D:\\QMT","symbols":["600000.SH","000001.SZ"]}
```

把 path 改为真实 QMT 安装根目录或 userdata_mini。full_tick/full-tick 都接受。
MiniQMT 业务请求必须显式 `backend:native`，不把 Python 的 SDK 默认值悄悄改成 native。
行情端口默认 58610，可指定 `quote_port`；`timeout` 为 0.1–60 秒，默认 5 秒。
doctor 可通过 RPC 指定 path，核验行情/账户文件指纹和账户队列是否存在，不建立服务连接。

成功为 `{"ok":true,"data":...}`，失败为 `{"ok":false,"error":"..."}`；非 null
请求 id 回显。RPC 查询失败退出码非零。server 对错误请求逐行报错后继续运行。
每个请求上限 1 MiB；超长行丢弃后继续处理下一行。stdout 只输出 JSON。

相同路径、端口和超时复用同一个 QuoteSession，每次仍发起新查询。改变配置会
关闭旧会话再连接。协议/查询失败丢弃会话，本次请求不自动重放；下一次请求可
建立新会话。输入校验失败保留健康会话。EOF 释放本进程拥有的 socket。
行情时间戳来自服务缓存，不代表实时推送。版本不匹配或服务不可用就报错。

账户请求示例（替换路径与账号）：

```json
{"id":2,"command":"account_snapshot","backend":"native","path":"D:\\QMT","account":"YOUR_ACCOUNT","account_type":"STOCK","timeout":5}
```

还可查询 `asset/positions/orders/trades`；`orders` 支持 `cancelable_only:true`。
只支持已核验的 Windows x64 普通股票账户。账户入口检查三个安装 DLL 的 SHA256，
只在私有 worker 中加载 ringbuffer.dll；没有 Python worker。账户/路径相同就复用 worker，
每次仍发新查询；切换账户重建。请求序号、session、记录长度和分片偏移均校验；
错误后关闭 worker，本次不重放，下一次请求重新连接。行情与账户的连接独立。

`account_snapshot` 顺序读取资产、持仓、委托、成交，`meta.atomic:false`。
`native_generation` 表示 worker 代次；`event_sequence_available:false`，
generation/sequence_start/sequence_end 的 0 不是有效事件游标。尚无原生账户推送。
不通过成交重新计算资产，不删除重复业务行。空列表必须有同次账户校验和明确结束回包。

父进程使用 Windows kill-on-close Job 管理 worker，EOF/超时关闭自己拥有的进程；
强制结束父进程也会终止 worker。供应商 C++ 对象、映射及模块由 worker 退出时回收，
不猜测析构 ABI。回复队列以随机会话号独占创建，仅尝试删除自己创建的文件；如果服务
仍持有映射，文件删除可能失败，不扫描或删除其他队列。账户 IPC 等待预算为 timeout，
首次文件指纹检查先于该预算，元数据 duration_ms 包含这部分时间。
worker 单条响应上限 16 MiB、列表最多 100000 行，超限报错。

在其他 Rust 程序直接使用 AccountSession 时，宿主必须分派同一 exe 的
`--internal-account-worker` 到 `qmt_trade::run_worker()`；qmtcli-rs 已完成此分派。
私有 worker 模式不是 agent 的公开调用契约。

## 当前交付边界

| 能力 | 状态 |
|---|---|
| CLI、RPC、JSONL、发现、行情 doctor/status | 已实现 |
| 行情快照、连接复用与心跳分流 | 已实现，入口回放通过；真实长连接仍待验收 |
| 四类账户记录解码 | 已实现，与既有 Python codec 的合成 fixture 对账 |
| Rust 账户 IPC、DLL ABI、隔离 worker、四项查询 | 已实现；实际安装 DLL + 自有合成服务通过，真实账户验收未完成 |
| 原生账户事件订阅、重连期间增量补齐 | 未完成，不在能力发现中标可用 |
| 大 QMT 公开证券资料、日线 OHLCV/金额、缓存快照 | 已实现，使用 formula 后端及独立协议配置 |
| 大 QMT 限价买卖及预览 | Rust 复用现有策略桥；隔离桥验收，不代表券商实盘验收 |
| 大 QMT 查委托、查成交、按系统委托号撤单 | Rust 复用现有策略桥；隔离桥验收 |
| 大 QMT 资产、持仓、MCP、批量历史下载、订阅、竞价专用数据 | 未完成 |

## 验证

MiniQMT 真实只读验收工具（开发验收使用 Python 和 psutil；Rust 运行不需要它们）：

```powershell
$env:QMTCLI_ACCOUNT = Read-Host 'MiniQMT account (not password)'
python .\experiments\accept_miniqmt.py --exe .\dist\rust\qmtcli-rs.exe --path D:\DFZQxtqmt_client_real_win64 --scope actual-miniqmt --snapshots 2 --idle-seconds 65 --receipt .\dist\rust\miniqmt-live.json
Remove-Item Env:\QMTCLI_ACCOUNT
```

需先正常启动、登录 MiniQMT。该工具不切换客户端、不修改登录配置。
无服务队列或未提供账户时记录 blocked；不把它记为验收成功。
账户仅从指定环境变量读取并通过 stdin 发送，不进入命令行或报告；报告仅记录
身份匹配标记、有限数检查、记录数、代次、公开行情时间及进程退出状态。
默认读取两次四项快照，再验证非法账户类型不会破坏会话、行情与账户会话独立、
空闲后可继续读取、EOF 关闭自己的 worker。`--snapshots` 支持 2–40 次，
`--idle-seconds` 支持 0–120 秒。合成服务必须标为 `--scope synthetic`。
这些检查不代表行情推送、账户事件、实际柜台断线恢复或完整 SDK 字段对账已完成。

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu test --release --locked --workspace --all-targets
cargo +1.99.1-x86_64-pc-windows-gnu clippy --release --locked --workspace --all-targets -- -D warnings
cargo +1.99.1-x86_64-pc-windows-gnu fmt --all -- --check
```

自动测试不连接真实券商。账户 fixtures 为合成二进制及由既有 Python decoder
产生的完整预期字段；包含 Int64 数量、中文备注和零委托 id，无真实账户数据。
具体进度及实际运行回执仍归 `openspec/changes/account-session-stream/`。

本机 GNU dlltool 在 windows-sys 的导入库生成阶段曾停滞；已有 LLVM 的
llvm-dlltool 可完成相同构建。本机验证命令在进程内把含该工具的私有目录
`F:\projects\_research\qmt-ida-20261031\llvm-dlltool`（文件名 dlltool.exe）
与 `C:\Program Files\LLVM\bin` 前置 PATH；未修改全局工具链配置。

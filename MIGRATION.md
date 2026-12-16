# danmaku-api 迁移说明

用 Rust 重写 LogVar/danmu_api 的进度记录。目标：**去掉 Node 运行时、单二进制、低内存**。

## 运行方式

```bash
./danmaku-api                  # 不带配置文件，全部使用内置默认值
./danmaku-api -c config.toml   # 使用指定 TOML 配置（也可用 --config）
```

配置模板见 `config.toml.example`。原环境变量名在 TOML 中一律改为小写下划线形式，
如 `TOKEN`→`token`、`BILIBILI_COOKIE`→`bilibili_cookie`、`DANMU_OFFSET`→`danmu_offset`；
所有字段均可省略，省略即取内置默认值。

## 当前进度（2026-12-16，五源 + 电影分集 + 标题/剧集匹配 + 多源弹幕合并 + 匹配/合并进阶规则 + Cookie 管理 + quarktv/弹弹play 兼容 + 搜索平台显示全部打通）

### 已移植并实测通过的源

| 源 | 搜索 | 分集 | 弹幕 | 实测结果 |
|---|---|---|---|---|
| **腾讯 tencent** | ✅ | ✅ | ✅ | 庆余年搜索 29 条、30 集分集、单集 51908 条弹幕 |
| **爱奇艺 iqiyi** | ✅ | ✅ | ✅ | 狂飙搜索命中、39 集分集、单集 6859 条弹幕；电影正片《流浪地球2》42818 条弹幕 |
| **优酷 youku** | ✅ | ✅ | ✅ | 搜索/分集通过；弹幕 mtop 签名打通，凡人修仙传 02 单集约 2.2 万条弹幕（时间/颜色/点赞正确） |
| **芒果TV mango** | ✅ | ✅ | ✅ | 歌手2024 搜索命中、14 集正片（黑名单+期数排序）、单期 40641 条弹幕；电影《独行月球》正片 22441 条 |
| **B站 bilibili** | ✅ | ✅ | ✅ | WBI 签名搜索命中凡人修仙传 ss28747、204 集正片（滤预告）、单集 4083 条弹幕（protobuf）；UGC(BV) 分集代码就绪但沙箱 IP 触发 412 风控 |

> ⚠️ 待办 / ⏳ 未移植 详见文末。

### 实测指标

| 指标 | 原 Node 版 | Rust 版 |
|---|---|---|
| 部署体积 | 119 MB（node_modules）+ 120 MB（node 二进制） | **4.4 MB 单文件** |
| 运行内存 RSS | 约 120 MB | 空闲 4~5 MB / 弹幕并发峰值 13~19 MB |
| 外部依赖 | Node + npm 包 | 无（rustls-native-roots 读系统 CA） |

### 标题/剧集匹配（2026-12-16 新增）
移植自原项目 `common-util.js` 的 `titleMatches` 算法，新增 `src/matcher.rs` + `src/t2s_table.rs`：
- **繁简归一**：从 opencc-js 的 `TSCharacters` 字典提取 3512 组繁→简单字映射（`OnceLock<HashMap>` 缓存），`慶餘年`→`庆余年`
- **杂音清理**：`TITLE_NOISE_FILTER` 正则去掉画质/配音/版本等噪音词（臻彩/真彩/国语/完整版…）
- **匹配策略**：剔除非文字符归一化 → 季号校验（第N季/S1/Season/特别篇S0）→ 包含匹配 → 相似度(阈值0.8) → 年份兜底
- **质量排序**：完全相等 > 前缀匹配 > 包含 > 其它，短标题优先
- **别名映射**：`TITLE_MAPPING_TABLE`（`别名->标准名;...`）应用到搜索结果
- **分集过滤**：预告/花絮/纯享/幕后等黑名单（用关键词表替代原版含 lookbehind 的巨型正则，Rust regex 不支持 lookbehind）
- **兜底策略**：不设兜底，严格过滤关联词——搜"狂飙"腾讯返回的全是"猎冰/扫黑风暴"等不含关键词的关联推荐，返回空比返回噪声更准确

实测对比（source=all）：

| 关键词 | 优化前 | 优化后 | 效果 |
|---|---|---|---|
| 庆余年 | 31 条（含大量无关剧） | 6 条 | 噪声清除，正片排最前 |
| 慶餘年（繁体） | 30 条 | 6 条 | 繁简归一命中 |
| 庆余年第二季 | 39 条 | 3 条 | 季号校验滤掉第三季，第二季排最前 |
| 狂飙 第1季 | 43 条 | 8 条 | 噪声词清理，"狂飙"排最前 |

相关 TOML 配置项已支持：`title_noise_filter`、`title_mapping_table`、`strict_title_match`、`episode_title_filter`。

## 架构

```
axum HTTP 层（兼容 /api/v2/* 路由）
   ├── 腾讯源（Rust 原生）: MbSearch / GetPageData / dm.video.qq.com
   ├── 优酷源（Rust 原生）: search.youku.com / openapi / acs mtop(MD5签名)
   ├── 爱奇艺源（Rust 原生）: homePageV3 / base_info(XOR+签名) / decode / cmts .br(brotli+protobuf)
   ├── 芒果TV源（Rust 原生）: mobileso(seqId签名) / showlist(月份分页) / getctlbarrage|rdbarrage
   ├── B站源（Rust 原生）: nav(wbi_img) / wbi/search/type(WBI签名) / pgc season|view / seg.so(protobuf)
   ├── 标题/剧集匹配层（src/matcher.rs）: 繁简归一 / 杂音清理 / 包含+相似度 / 季号校验 / 分集黑名单
   ├── 繁简字典（src/t2s_table.rs）: opencc TSCharacters 3512 组映射
   ├── 多源合并层（src/merger.rs）: $$$ 多源ID / 时间轴对齐(文本投票) / 分钟桶去重(X N) / 集号对齐(+E区间重映射)
   ├── 进阶规则层（src/rules.rs）: DANMU_OFFSET 时间偏移 / AUTO_MATCH 季集映射 / CUSTOM_MERGE 配对·阻断·集数路由
   │     └─ 反查索引: anime_title_index(剧名) + vid_meta(vid→剧名/季/集)，供 offset/route 取上下文
   ├── Cookie/鉴权层（src/http_client.rs + api.rs）: 共享 B站 Cookie(按域名自动注入) / ADMIN_TOKEN 管理鉴权 / /api/cookie/* 管理接口
   └── QuickJS 扩展层（独立线程 actor）: scripts_js/*.js 自定义规则
```

**QuickJS 的定位**：不是替代整个 Node，而是嵌入式脚本扩展层。改 `scripts_js/*.js` 即可扩展规则，无需重编译。

## API 接口

- `GET /api/v2/search/anime?keyword=X&source=tencent|youku|iqiyi|mango|bilibili|all`
- `GET /api/v2/search/episodes?anime={source}:{id}`（如 `tencent:rjae621myqca41h`）或 `?anime=剧名`（quarktv / 弹弹play 传剧名：自动搜索+匹配后逐源取分集，返回 `animes:[{animeId,animeTitle,episodes}]` + 顶层 `episodes`；episode_id 带 `{source}:` 前缀便于 comment 正确路由）；可选 `&episode=N` 按集号过滤
- `GET /api/v2/comment/{source}:{vid}`（如 `tencent:j0032ubhl9s`）：每条弹幕同时输出 `text/time/mode/color` 与弹弹play 标准 `p`（`时间,模式,25,颜色,0,0,0,ID`）/`m`（文本）字段，供 quarktv 等按 p/m 解析的客户端使用
- `GET /api/v2/bangumi/{source}:{id}`
- `GET /api/v2/match?title=X&season=&episode=&source=`（自动匹配，应用 AUTO_MATCH_MAPPING_TABLE）
- `POST /api/v2/match`（与原版一致，JSON body `{"fileName":"..."}`；也接受 `title`/`query` 别名 + 可选 season/episode/source；缺 fileName 返回 400）。GET/POST 共用同一匹配核心逻辑。
- `GET /api/config`（含三条进阶规则计数 + cookie/admin 配置状态）、`GET /api/logs`
- Cookie 管理（**需 ADMIN_TOKEN**，query `?token=` 或路径第一段 `/:token/...` 两种写法均可）：
  - `GET /api/cookie/status` — 当前 Cookie 登录态（调 B站 nav 验证）
  - `POST /api/cookie/verify` — body `{"cookie":"..."}` 校验指定 Cookie；`****` 表示校验已保存的
  - `POST /api/cookie/save` — body `{"cookie":"..."}` 校验通过后写回 `bilibili_cookie` 到 TOML（未指定 `-c` 时仅内存生效）并即时生效
  - `POST /api/cookie/qr/generate` — 生成扫码登录二维码
  - `POST /api/cookie/qr/check` — body `{"qrcodeKey":"..."}` 轮询扫码，成功后返回可用 Cookie

ID 用 `{source}:{id}` 前缀区分来源，无前缀默认 tencent。
- 爱奇艺电影：搜索返回 `iqiyi:movie_{qipuId}`，分集返回 `v_xxx` 视频 ID。
- 芒果TV：分集/弹幕 ID 为 `{cid}_{vid}`（如 `mango:645759_20945128`）；电影为 `mango:movie_{cid}`。
- B站：搜索返回 `bilibili:ss{season_id}`（番剧）或 `bilibili:bv{bvid}`（UGC）；分集/弹幕 ID 为 `{aid},{cid}`。

## systemd 服务

两套服务并存，可随时切换：

- `/etc/systemd/system/dammu.service` — 原 Node 版
- `/etc/systemd/system/danmaku-api.service` — Rust 版（二进制 `/opt/dammu/danmaku-api`，ExecStart 可按需加 `-c /opt/dammu/config.toml`）

```bash
systemctl daemon-reload
systemctl enable --now danmaku-api
systemctl status danmaku-api
```

切回 Node 版：`systemctl stop danmaku-api && systemctl start dammu`

## 待办清单

1. **Cookie 管理**：✅ 已移植（2026-12-16，见下「Cookie 配置与管理」章节）：`BILIBILI_COOKIE` 配置 + 按域名自动注入 + `/api/cookie/*` 五个管理接口 + `ADMIN_TOKEN` 鉴权。Rust 无豆瓣源，故未实现 `DOUBAN_COOKIE`。
2. **管理接口/Web UI**：✅ Cookie 管理 HTTP 接口已移植；config/logs 已有只读接口；env 写入（通用 `/api/env/*`）、favorite、Web UI 未移植。（对观众体验影响小）
3. **弹幕后处理**：简繁转换输出、ASS 格式、颜色渐变、时间轴偏移未移植。（锦上添花）
4. **标题匹配进阶**：✅ `AUTO_MATCH_MAPPING_TABLE`（季/集级自动映射）已移植（见上）；AI 辅助匹配（`AI_*` 需外部 LLM）、bangumi-data 元数据辅助（`USE_BANGUMI_DATA` 需元数据索引）未移植——遵循"低内存单二进制、无外部依赖"目标，且需新建 `/api/v2/match` 完整匹配索引库。当前已覆盖剧名/季号/别名 + 季集映射。
5. **合并进阶**：✅ `CUSTOM_MERGE_RULES` 自定义配对（block/force + E 区间集数路由）、`DANMU_OFFSET` 跨源时间偏移已移植（见上）；季度集数地图的核心用途（跨源集数错位）已由 CUSTOM_MERGE 的 E 区间路由覆盖。未移植：合集切片（`HONGGUO_MERGE_ALL_EPISODES` 类分片合并）、原版 3858 行 `merge-util.js` 中依赖 bangumi/TMDB 的季度边界推导、复杂合集进度索引——均依赖元数据/特定站点私有逻辑，垂直切片暂不覆盖。核心链路（自动配对 + 集号对齐 + 时间轴对齐 + 去重计数）完整。

### ✅ 多源弹幕合并（已移植并实测）

体验优先级最高的功能已完成。核心是 `$$$` 分隔的多源 ID（与原版 `MERGE_DELIMITER` 一致），贯穿搜索→分集→弹幕三层：

- **搜索层**（`source=all`）：标题标准化后相同的异源条目自动合并成一条 `merge` 条目，anime_id 形如 `tencent:rjae621myqca41h$$$youku:xxx`，放结果最前。实测"庆余年"生成 2 条合并条目（腾讯+优酷，含第二季）。
- **分集层**：对 `merge` anime 并发拉取各源分集，按标题集号（第N集/话/期、EP N）对齐，同集多源 episode_id 用 `$$$` 拼接。实测凡人修仙传（优酷30集+B站204集）→ 204 集，其中 30 集多源对齐。
- **弹幕层**：对 `$$$` episode_id 并发拉取各源弹幕，**时间轴对齐**（弹幕最多源作基准，按弹幕文本匹配投票算全局偏移，带匹配率/集中度防误对齐阈值）→ **分钟桶去重**（`GROUP_MINUTE`，同文本合并显示 `X N`、来源标签 `＆` 连接、like 累加、取最早时间）→ 输出。实测凡人修仙传第1集：优酷 18334 + B站 4071 → 合并去重后约 21250 条，667 条含 `X N` 计数，来源标签正确。

**配置开关**（`config.toml`，改后需重启）：`merge_enabled`（默认 true）、`merge_min_match_ratio`（默认 0.15，跨真实平台文本重合率低故比原版宽松）、`merge_group_minute`（默认 1）。单源请求完全不受影响（无 source 字段输出，向后兼容）。5 个单元测试覆盖 ID 拆分/文本归一/集号提取/去重计数/时间对齐。

### ✅ 匹配/合并进阶规则（2026-12-16 新增，`src/rules.rs`）
移植原项目三个进阶 util，全部在现有路由内闭环，无需外部元数据：

| 规则 | TOML 字段 | 落地点 / 接口 | 实测 |
|---|---|---|---|
| **AUTO_MATCH_MAPPING_TABLE** | `auto_match_mapping_table` | 新增 `GET /api/v2/match?title=&season=&episode=`，解析文件名 SxxExx → 查映射表 → 改写季集 → 用目标剧名搜索 | `永生 S05E02 -> 永生 S01E58`：实测返回 season=1, episode=58, matchedByMapping=true |
| **DANMU_OFFSET** | `danmu_offset` | comment 路由（单源+多源），按 vid 反查剧名/季/集/来源应用时间偏移；search/anime 记录剧名、episodes 记录 vid 元数据 | `庆余年:30`：实测 53003 条弹幕 time 全部 +30s（0→30.0），日志确认命中 |
| **CUSTOM_MERGE_RULES** | `custom_merge_rules` | 搜索层 block 阻断异源配对；分集层按 E 区间路由做集数重映射（解决跨源集数错位） | 单测覆盖 block/force 配对/集数路由（副源 E28~30 → 主源 E1~3 对齐） |

**解析细节**（对齐原版语义）：
- **DANMU_OFFSET**：`剧名[/S季][/E集][@来源|all][%]:秒`，逗号分隔；匹配优先级 集级 > 季级 > 剧级、来源特定 > all > 无限定；绝对模式 `time+offset`、百分比模式 `time*(duration+offset)/duration`，均 clamp ≥0。剧名用繁简归一化比对，支持完整剧名（如"钢铁侠2"尾数）匹配。
- **AUTO_MATCH**：`源剧 S季E集[~E集] -> 目标剧 S季E集[~E集] [@平台]`，分号分隔；开放规则（无 ~）从起点集往后映射、有界规则区间一对一；源允许 S00（特别篇），目标须 S01+；目标剧自动去年份/【类型】；有界优先于开放、开放取起点最大者。
- **CUSTOM_MERGE**：`副源[/S季]@来源 -> 主源[/S季]@来源 | E起~E终>E起~E终`（合并）或 `×`（阻断），分号分隔；多段路由逗号分隔；剧名归一后严格相等 + 季号 + 来源三重校验。

**路由**：`GET /api/v2/match`（query 参数）与 `POST /api/v2/match`（JSON body，原版 `{"fileName"}` 格式，兼容 `title`/`query` 别名）均支持（各含 `/:token/` 前缀版），共用 `match_core` 逻辑，返回 `{animeId, animeTitle, season, episode, matchedByMapping, platform, candidates}`。缺 fileName 返回 400（对齐原版）。`GET /api/config` 新增 `danmu_offset_rules`/`auto_match_rules`/`custom_merge_rules` 三个计数字段。

`src/rules.rs` 共 8 个单元测试 + merger 集数重映射 1 个测试，全部通过；端到端实测 AUTO_MATCH / DANMU_OFFSET 通过。

### ✅ Cookie 配置与管理（2026-12-16 新增，`src/http_client.rs` + `api.rs`）
移植原项目 `cookie-util.js` 的 Cookie 能力，服务 B站大会员/登录可见内容。Rust 无豆瓣源，故只实现 `BILIBILI_COOKIE`（不实现 `DOUBAN_COOKIE`）。

- **配置**：`config.toml` 的 `bilibili_cookie`（完整 Cookie 字符串，需含 `SESSDATA` + `bili_jct`）和 `admin_token`（管理接口专用 token，未配置时回退到 `token`）。
- **注入链路**：`HttpClient` 持共享 Cookie（`Arc<RwLock<String>>`），按域名（`*.bilibili.com` / `biliapi.net` / `biliintl.com`）自动注入 `Cookie` 请求头。B站 6 个请求点（nav / wbi search / pgc season / view / duration / seg.so 弹幕段）全覆盖；其他源不受影响。管理接口保存 Cookie 后**即时生效，无需重启**。
- **管理接口**（需 ADMIN_TOKEN 显式鉴权，默认 token 87654321 的免 token 兼容不适用）：status / verify / save / qr:generate / qr:check 五个，均支持 `?token=` 与 `/:token/...` 两种写法。save 校验通过后写回 `config.toml` 的 `bilibili_cookie` 行（替换注释行或追加；默认运行未指定 `-c` 时仅内存生效）。
- **鉴权**：`admin_ok` — 必须显式带 token；配了 ADMIN_TOKEN 时只认它，否则回退到 TOKEN。无 token / 错 token 均返回 401。
- **实测**（临时注入 `ADMIN_TOKEN=testadmin123`）：
  - 鉴权：无 token / 错 token → 401；正确 token（query + 路径两种）→ 200 ✅
  - status：未配置 → `{isValid:false, error:"未配置Cookie"}` ✅
  - verify：`{"cookie":"abc=123"}` → 格式不完整提示；`****` → 校验已保存项 ✅
  - qr/generate：真实请求 B站返回二维码 URL + qrcode_key ✅；qr/check 未扫码 → `code 86101 未扫码` ✅
  - save：假 Cookie 走 nav 验证失败 → 拒绝写入，`config.toml` 未被污染 ✅
  - 域名注入：单测验证 bilibili 域名命中 / 腾讯爱奇艺不命中 / 共享 Cookie 更新即时可见 ✅
- **未实现**：Cookie 写入各部署平台环境变量（handler.setEnv）、扫码会话内存表（原版 qrLoginSessions，仅用于短期状态，功能等价省略）、Cookie 参与 APP 端代理搜索的 access_key 提取（Rust 无代理搜索）。无真实登录 Cookie 时无法验证「有效 Cookie → nav isLogin=true → save 成功」这一正向分支，逻辑已按原版对齐。
- 新增单测 5 个（过期时间解析 ×2、百分号解码、域名判断、共享 Cookie 更新），全项目 **33 个测试通过**。

### ✅ quarktv / 弹弹play 客户端兼容（2026-12-16 新增，`src/api.rs` + `models.rs`）
quarktv（夸克网盘 TV 客户端）内置弹幕接口原本指向已离线的 `logvardanmu.konfan.cn/87654321`，换成 Rust 版后搜不到弹幕。原因是两处协议不兼容，已修复：

1. **comment 缺 p/m 字段**：quarktv 的 `commentJsonToXml` 只读 `comments[].p`（参数串）和 `.m`（文本）。Rust 版原本只输出 `text/time/mode/color`，导致 p/m 全空、弹幕被全部跳过。现 `Comment` 新增可选 `p`/`m`，由 `with_danmaku_fields()` 在 comment handler 输出前统一生成：`p = "时间(1位),mode,25,颜色,0,0,0,ID"`（8 字段，弹弹play 标准），`m = text`。原 text/time 等字段保留，向后兼容；DANMU_OFFSET 在生成 p 之前应用，偏移后的时间会正确进 p。
2. **search/episodes 只认 ID**：quarktv 传的是剧名关键词（如 `庆余年`），Rust 版原把它当 `{source}:{id}` 直查导致 0 集。现按参数形态分流：`looks_like_anime_id()` 判断含 `:` 或 `$$$` → ID 直查（原逻辑不变）；否则 → `search_animes_by_title()` 剧名搜索+标题匹配，逐源取分集。返回 `SearchEpisodesResult{ episodes, animes }`：`animes[].episodes[]` 对齐原版（`parseBuiltinSearchList` 用），顶层 `episodes` 兼容旧客户端（`findEpisodeList` 用）。**剧名路径的 episode_id 强制加 `{source}:` 前缀**（否则 quarktv 拼 `comment/{id}` 会落到默认 tencent 源）。可选 `&episode=N` 按集号过滤。
- **实测**（quarktv 三步调用链）：
  - 云搜 `search/episodes?anime=庆余年` → 4 个 anime / 顶层 86 集，episode_id 带 tencent 前缀 ✅
  - 自动搜 `&episode=1` → 正确过滤到第 1 集 ✅
  - `comment/{id}?format=json` → 53003 条，p=`0.0,1,25,16733181,0,0,0,0`、m=文本，模拟 `commentJsonToXml` 转 XML **53003 条全部可解析**（修复前 0 条）✅
  - 多源：`狂飙` → iqiyi/youku/bilibili/mango 各源前缀正确；iqiyi 带前缀 id 取弹幕 6839 条、p/m 齐全 ✅
  - 兜底 `search/anime → bangumi` 路径仍可用 ✅
- 新增单测 3 个（p/m 生成、ID 形态判断、episode 过滤），全项目 **28 个测试通过**。
- 说明：quarktv 的 `normalizeBaseUrl` 会去掉 URL 尾部的 `/87654321`，因此把内置地址填成 `http://<host>:9321/87654321` 或 `http://<host>:9321` 均可（`token` 默认 87654321 允许免 token）；`format=json` 本就是默认值。

**补充修复：搜索结果平台显示**（`decorate_anime_titles` / `decorated_title`）。原版每个源构造 animeTitle 时统一拼「`(年)【类型】from 平台`」（如 `庆余年 第二季(2024)【国产剧】from tencent`），Rust 版原本只返回纯标题，用户看不到来源。现于聚合层在**匹配与索引写入之后**追加该后缀：
- 普通条目 `from` 用 source 代号（tencent/youku/iqiyi/imgo/bilibili，芒果→imgo 对齐原版）；合并条目用各源代号以 `&` 连接（如 `from tencent&youku`）。
- 幂等保护（标题含 `from ` 跳过）；放在 `anime_title_index` 写入之后，**不污染** matcher 与 DANMU_OFFSET/CUSTOM_MERGE 的剧名反查（索引存纯标题）。
- search/anime 与 search/episodes（剧名路径）均已生效。实测：`庆余年(2019)【多源合并(腾讯+优酷)】from tencent&youku`、`庆余年第三季(2026)【电视剧】from tencent`；匹配回归正常（狂飙/永生/庆余年）。新增单测 1 个，全项目 **29 个测试通过**。

### 踩坑记录：优酷弹幕 mtop 签名（已解决）

优酷弹幕曾返回 0 条且无报错，排查后是两个独立问题叠加：

1. **token 缺一半**：mtop 需要服务端下发的 `_m_h5_tk` **和** `_m_h5_tk_enc` 两个 token，请求时必须成对回传。原实现只取了前者、enc 传空 → `FAIL_SYS_TOKEN_EMPTY`。修复：用 `headers().get_all(SET_COOKIE)` 拼接全部 set-cookie（reqwest 会把多个 header 分开，单个 `.get()` 会漏），再分别提取两个 token 回传。
2. **JSON 字段顺序破坏签名**：JS 用 `JSON.stringify` 保持插入顺序（`msg`/`sign` 追加在末尾），而 serde_json 默认按字母序重排，导致 `data` 字节不同 → mtop sign 校验失败但静默返回空。修复：手动 `format!` 拼 JSON 字符串，严格复刻 JS 字段顺序。
3. **字段类型不兼容**（真正的"0 条无日志"元凶）：响应里 `code`/`playat`/`voteUp` 是**数字**，Rust 定义为 `Option<String>` 导致整段解析失败、被 `if let Ok` 吞掉。修复：用 `deserialize_with = "num_or_str"` 兼容数字/字符串。

> 排查手法：用 Python 复刻 JS 签名逻辑直接打 mtop，确认签名正确后锁定问题在 Rust 解析层——比在 Rust 里盲加日志快得多。

### 踩坑记录：爱奇艺 XOR + brotli/protobuf（已解决）

爱奇艺是三源里链路最长的，一次打通：

1. **video_id → entity_id 的 XOR**：`parseInt(vid,36) ^ 0x75706971676c`，结果 < 900000 时取 `100*(x+900000)`。注意 `base_info` 签名要按 key 排序拼 `k=v&...&secret_key=howcuteitis`，MD5 后**转大写**（与优酷小写相反）。
2. **分集结构有两代**：新版在 `video_list` 块的 `data.data[].videos`，旧版在 `album_episodes` 块的 `group.videos.feature_paged`（对象，需 `Object.values().flat()`）。狂飙走旧版。
3. **decode 后的 tvid 可能是坏的**：`pcw-api.iq.com/api/decode/{tvid}` 解码出的新 tvid 请求 baseinfo 常返回"参数错误"，源码有回退逻辑——失败时用**原始 tvid**。Rust 复刻了这一回退（诊断证实原始 tvid 反而可用）。
4. **brotli + protobuf**：`.br` 分片是 brotli 压缩流，`brotli` crate 3.x 用 `Decompressor::new(&raw, buf).read_to_end()`（没有顶层 `decompress` 函数）。解压后首字节 `<`(60) 走 XML，否则走手写 protobuf varint 解析：field 6=块、块 field 1=时间基准、块 field 2=弹幕项，项 field 2=内容/6=秒/8=颜色(16进制)/14=点赞。

> 同样用 Python 复刻整条链路（搜索→XOR→base_info→decode→.br→brotli→protobuf）先验证数据结构，再把确认过的算法逐段搬到 Rust，避免照搬源码里可能过时的分支判断。

### 踩坑记录：爱奇艺电影分集（已解决）

电影 `movie_{qipuId}` 之前返回错误 videoId，对比原版 `_getMovieVideoId` 发现三点差异：
1. **端点不同**：电影用 `mesh.if.iqiyi.com/tvg/v2/lw/base_info`（不是剧集的 `www.iqiyi.com/prelw/...`）。
2. **参数版本不同**：`pcv/app_version=13.103.23529`、`scale=125`、`ad_ext.r=2.5.0-ares6-pure`（剧集是 13.082/100/2.2.0）。
3. **提取方式不同**：从 `data.base_data.page_url` 的 `v_xxx.html` 提取 videoId（`share_url` 是短链无 v_），不是递归找纯数字 tvId。提取出的 `1yzsojq1cg8` 是 base36，后续走标准 decode→数字 tvid→弹幕链路。实测《流浪地球2》42818 条弹幕。

### 踩坑记录：芒果TV（已解决）

1. **搜索签名**：`did=md5("danmu-api-mango-"+毫秒时间戳)`，`seqId=md5(did+"."+时间戳)`；搜索 UA 必须是 Android Dalvik，其他接口用浏览器 UA。
2. **类型兼容**：搜索返回 `mediaRebirthV2` 和新增的 `mediaRebirthV3`（流浪地球3 命中 V3），字段结构一致，两者都要处理。
3. **弹幕双链路**：先请求 `getctlbarrage`，但很多片源返回的 data 里**没有** `cdn_list`/`cdn_version`（实测歌手2024 就没有），此时必须回退到 `rdbarrage?vid=&cid=&time={i*60000}` 逐分钟拉取。只做新版会拿到 0 条。
4. **弹幕时间单位**：`item.time` 是**毫秒**，需 `/1000` 转秒；`v2_position` 1→顶端(mode5)/2→底部(mode4)；`v2_color` 取 color_left/color_right 的 RGB 均值。
5. **分集过滤**：showlist 按 `tab_m` 月份分页拉全部（不能只取第一页），再过滤 `isnew=="2"` 预告 + 专属黑名单（纯享/超前营业/花絮等）；综艺按"第N期"排序。实测 40 条原始 → 14 集正片。

### 踩坑记录：B站 WBI 签名 + seg.so protobuf（已解决）

1. **WBI 签名**：先从 `x/web-interface/nav` 的 `wbi_img.img_url/sub_url` 取文件名（去掉扩展名）拼成 64 位串，按固定 64 元素 MIXIN_TABLE 重排取前 32 位得 mixin key；签名时参数加 `wts`（秒级时间戳），按 key 排序拼 `k=v&...`，末尾追加 mixin key 后 MD5 得 `w_rid`。nav 返回 `-101`（未登录）也带 wbi_img，照常可用。mixin key 用 RwLock 缓存 1 小时。
2. **分集两代**：番剧 `ss{season_id}` 走 `pgc/view/web/season` 的 `main_section.episodes`（+ section 接口回退），要过滤 `badge=="预告"` 的预告集（凡人修仙传 325 条原始 → 204 集正片）；UGC `bv{bvid}` 走 `x/web-interface/view` 的 `pages`。分集 vid 为 `{aid},{cid}`。
3. **时长单位是微秒**：番剧 ep 的 `duration` 是微秒（如 1203160 = 1203 秒），分片数 = `ceil(秒/360)`；弹幕接口的 `progress` 是毫秒，`/1000` 得秒。
4. **seg.so 是 protobuf**：`type=1&oid={cid}&segment_index=N` 返回二进制，外层 field 1 (length-delimited) = DanmakuElem 列表；内层 field 2=进度ms/3=模式/5=颜色/7=内容/12=id串/15=点赞。手写 varint 解析器即可，无需 protobuf 依赖。实测《凡人修仙传》单集 4083 条弹幕，mode 含 1/4/5。
5. **环境限制**：UGC 的 `x/web-interface/view` 在沙箱 IP 频繁请求下返回 **412 风控**（HTML 而非 JSON），番剧 season 接口不受影响。代码逻辑与原版一致，真实用户环境可用。

### 踩坑记录：标题/剧集匹配（已解决）

1. **繁简字典方向**：opencc-js 的 `STCharacters` 是简→繁，`TSCharacters` 才是繁→简（用 `慶餘年` 验证：TS 得 `庆余年`，ST 得 `慶餘年`）。提取 TSCharacters 的 3512 组单字映射内嵌为 Rust 静态表，`OnceLock<HashMap>` 懒加载，避免线性查找。
2. **正则不支持 lookbehind**：原版 `EPISODE_TITLE_FILTER` 是带 `(?<!...)` 的巨型正则（防止误伤"生化危机/反应"等词），Rust 的 `regex` crate 不支持 lookbehind。改用关键词黑名单表 + `contains`，覆盖预告/花絮/纯享/幕后等主要场景。
3. **季号校验顺序**：季号校验必须在包含匹配**之前**执行，否则搜"庆余年第二季"时"第三季"会因包含"庆余年"而误通过。原版 `querySeason>1` 时只校验标题中**明确写出**的季号，无季号的长剧不拦截。
4. **兜底反噬**：初版加了"过滤后为空则回退全部结果"的兜底，结果腾讯搜"狂飙"返回的全是关联推荐词（猎冰/扫黑风暴，不含关键词），matcher 正确滤空后兜底又把 33 条噪声放回——与"准确"目标相悖。最终去掉兜底，严格过滤。
5. **匹配打分排序**：完全相等(3) > 前缀匹配(2) > 包含(1) > 相似度命中(0)，同级按标题长度排序，保证"庆余年"正片排在"庆余年第三季"前面。
6. **测试断言陷阱**：`normalize_title_for_match` 只做繁简+剔除非文字符，**不做**噪声词过滤（那是 `Matcher.matches` 里 noise_re 的职责），单元测试需分层验证。

### 踩坑记录：多源合并（已解决）

1. **原版以 dandan 为时间基准**：`alignSourceTimelines` 以弹弹play 中转源为基准算偏移，我们没有该源。改为「弹幕数量最多的源作基准」，并放宽 `min_match_ratio`（原版 0.8 针对高度重合的中转源，跨真实平台文本重合率低）。基准源选择时长度相同要取靠前的（Rust `max_by_key` 取最后一个相等元素，导致测试中基准选错）。
2. **去重用分钟桶而非 10ms**：初版照搬原版 `n=0` 的 10ms 相邻聚类，跨源弹幕时间很难精确落在 10ms 内，去重仅减少 22 条。原版实际配置 `GROUP_MINUTE=1`，走 `floor(time/60)` 分钟桶分支——改用后可聚合约 1900 条、产生 667 条 `X N` 计数，符合原版行为。
3. **来源标签层级**：模块层 `merge_comment_lists` 用原始 source key（tencent/youku）做去重分组与标签，路由层再映射为中文展示标签（腾讯/优酷）写入 Comment 的 `source` 字段。单源不输出该字段（`skip_serializing_if`），完全向后兼容。
4. **X N 计数降噪**：显示计数 = `round(条数 / 独立来源数)`，避免同一来源内的重复被夸大；仅 >1 时用窄空格 `\u200A` 拼接 `X N`。
5. **优酷剧集 ID 损坏**：搜索返回的优酷 anime_id 常含 `efbfbd`（UTF-8 替换字符），这类 ID 的分集接口返回 `total=0`。合并验证改用 ID 完好的代表作（凡人修仙传 `eaea48e7a4c746c7b62b`）。

### 踩坑记录：Cookie 注入与鉴权（已解决）

1. **共享 Cookie 而非启动时快照**：若把 Cookie 存成 `HttpClient` 的普通 `String` 字段，管理接口 save 后本进程内不生效、必须重启。改用 `Arc<RwLock<String>>`，HttpClient 与各源、管理接口持有同一个句柄，save 后即时生效。
2. **统一注入点**：B站 6 个请求点里 5 个走 `get_text`/`get_bytes`、1 个（seg.so 弹幕段）原先直连底层 client 且带 `Content-Type`。给 HttpClient 加 `get_bytes_with_headers`，把 Cookie 注入收敛到 `apply_cookie`（按域名判断），所有请求一次覆盖，避免逐处漏加。
3. **鉴权兼容**：axum 同一 handler 要匹配 `/api/cookie/status` 与 `/:token/api/cookie/status` 两种路由，token 用 `Path<HashMap>` + `Query<HashMap>` 统一提取（无动态段时 HashMap 安全返回空）。管理接口必须显式带 token，不能沿用默认 token 87654321 的免 token 兼容，否则等于公开写入接口。
4. **`text()` 消费 resp**：qr/check 要先从 `resp.headers()` 取 Set-Cookie，再 `resp.text().await`（后者消费 resp），顺序颠倒会触发 borrow-after-move 编译错误。
5. **假 Cookie 与风控**：无真实登录 Cookie 时，B站搜索在本沙箱 IP 本就返回空（历史 412 风控），带假 Cookie 结果一致——确认 Cookie 注入未破坏原链路；正向 save 分支需真实 Cookie 才能验证。

## 编译

```bash
cd /workspace/danmaku-api
cargo build --release
```

运行：`./danmaku-api`（默认）或 `./danmaku-api -c /opt/dammu/config.toml`；配置模板见 `config.toml.example`。JS 扩展脚本在 `/opt/dammu/scripts_js/*.js`。

## 注意事项

- 沙箱有 TLS 中间人代理（zeroproxy），故 reqwest 用 `rustls-tls-native-roots` 读系统 CA；真实服务器同样适用。
- 各平台接口可能变更，需持续维护。
- **Cookie 配置**：在 `config.toml` 填 `bilibili_cookie`（完整 Cookie 串，含 SESSDATA + bili_jct）后带 `-c` 重启，或通过 `/api/cookie/save`（带 admin_token）在线保存。填 `admin_token` 可让管理接口与观众 token 分离；未填则用 `token` 作为管理 token。二维码登录走 `/api/cookie/qr/generate` + `/qr/check`。
- 原项目 4.6 万行 JS，本实现为垂直切片：先把高频源做通，其余按待办推进。

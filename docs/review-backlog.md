# 审查积压（Review backlog）

在 *Review budget and triage*（AGENTS.md）下判定为有效但超出范围的发现，以及没有任何一轮关闭的已知缺口。这里没有任何一条是在声称行为正确——每条都是一次决定：把这项工作排期，而不是在暴露它的那次改动里顺手做掉。

在一轮被分诊时就补记，不要拖后：轮次、严重度、为何延后，以及把它带回来的触发条件。它的工作落地后删掉该条，并在提交或发布说明里讲明。

**关于下文的历史层级用语（2026-10-29 补记的换算说明，不改写任何历史条目）。** 下文按写作时的分层术语（`A1`／`A2`／`tier-B`／`A 层`）记录当时的结论；那套分层已被设计评审商定的两维分类取代（`docs/architecture-test-remediation-plan.md` 顶部的状态声明给出了完整口径）。读旧条目时按此换算：

- 旧的“A1”（smoke runner／纯无头测试，代码判定）→ 按**是否打扰**拆开：headless 测试与经证实不启动 app、不抓屏、不注入输入也不重启实例的 smoke runner 属 **M1**（日常门禁）；会启动真实 AppKit 视图树的 GUI smoke runner 属 **M2**。旧条目里“A1 断言”读作“M 类断言”即可，判定权本来就在代码。
- 旧的“A2”（e2e 场景）→ **M2**：代码判定、会打扰。旧条目里的 `--include-focus`／`--include-screen`／`--include-prefs` 及退出码 75 的记录照旧有效。
- 旧的“tier-B 证据”／“人工实机验证”／“agent 或人判定” → **A 类**，且 A 类永远不是门禁证据：agent 读状态或**已存在**的截图文件是 **A1**，必须实时观看（实时 UI 审查、e2e 运行分诊）是 **A2**。
- 晋升规则不变、只是换词：agent 审查发现的回归必须落成一条 **M 类断言**，或新增一个使之可断言的状态字段。

注意旧术语“A1／A2”与新格子的“A1／A2”同名而含义不同：旧 `A1/A2` 是代码判定的门禁层，新 `A1/A2` 是 agent 判定的非门禁格子。因此本文件的历史条目**不逐条改写**，需要新读法时看这张表。

## 未决

| # | 事项 | 来源 | 严重度 | 为何延后 | 重新审视的触发条件 |
| --- | --- | --- | --- | --- | --- |
| 105 | 富文本对象回收的两个残余：①回收只在一次成功的历史写盘之后执行，因此用户停止复制后，一个已释放的 payload 会留到下一次保存或下次启动（数据安全，只是延迟回收）；②文件级「提交后实际删除」没有在生产保存线程上断言——回收测试改为断言纯规则 `may_release`（已提交索引 / live history / in-flight 三者都不引用才可删），因为进程级队列与按线程隔离的缓存目录在并行测试里会互相抢候选 | clipboard-rich-text 代码审查 round 4（2026-12-10） | MEDIUM（延迟回收与测试仪器，均不影响正确性方向：只删三者都不引用的对象） | 生产线程上的端到端断言需要一个可注入的保存线程与隔离存储实例，属测试基建；延迟回收的安全方向已由 `save_history()` 请求与下次启动清扫兜住 | 下次改动回收/保存线程，或补可注入的保存线程时 |
| 103 | 粘贴写回只返回 `bool`，不返回本次发布的 `changeCount`：固定面板的 hand-back 在写完之后再读一次全局 changeCount，期间若有别的写入者，可能把别人的内容绑定给本次请求。纯文本/图片写回同样如此（既有机制），富文本只是又一条写回路径 | clipboard-rich-text 代码审查 round 1（2026-12-10），reviewer 判 MEDIUM | MEDIUM（归属竞态；影响固定面板的粘贴/删除判定） | 修它要把「发布版本」贯穿所有写回入口（纯文本、图片、文件、富文本）与 `paste_handback::begin`，属于现有粘贴机制的独立改动，不是本功能引入的缺口；本轮的富文本写回已补上「标记必须真的写进 item，否则拒绝发布」这一条 | 下次改动粘贴写回或 hand-back 目标判定时 |
| 104 | 富文本的**目标端**断言目前只有手工证据（TextEdit 粘贴后另存 RTF 含 `\b` 粗体 run，2026-12-10），没有脚本化的 M2 场景从选择器发起粘贴并自动读取目标应用里的 RTF/HTML/纯文本对照 | clipboard-rich-text 代码审查 round 1，reviewer 判 MEDIUM | MEDIUM（验证缺口；功能本身的捕获/写回已有 M1 断言与手工端到端证据） | 写一条新 e2e 场景要驱动真实选择器、真实粘贴并读回目标应用格式，属独立的测试仪器建设；本轮的 M2 已按用户授权手工跑通并记录证据 | 下次改动富文本粘贴路径，或补 `scripts/e2e/` 场景时 |
| 102 | 抬升诊断把「CG 全量列表里没有这个窗口」直接当成 `target_gone`（`raise_diagnostics::presence_evidence` 的 `Some((false, _)) => (Some(false), true)`），但收集路径明确会把 CG 未列出、AX 仍能识别的窗口补成卡片（`collect.rs` 的 AX-only 回填，orderOut 的设置窗口就是例子），因此这种窗口的一次抬升失败会在诊断里被记成「目标已销毁」。改为记录「未列出」，只在有独立证据时才报已销毁 | dock-offscreen-presence 代码审查 round 3（2026-12-10），reviewer 判 LOW 并建议延后 | LOW（仅开发诊断的措辞，不影响任何用户可见判定：`target_gone` 只喂给终态分类记录） | 同一轮已把用户可见的判定改对（`window_presence` 先 CG 全量、再实时 AX 确认，`OtherOwner` 直接拒绝），诊断措辞的收窄属于测试仪器严谨性，按分诊规则可延后；改它要动终态分类的证据语义 | 下次改动 `raise_diagnostics` 的终态证据或 CG/AX 存在性判定时 |
| 98 | e2e 三场景的定性诊断（2026-12-06）：**`panel-action-keys` 的冻结根因已查明，是真实产品缺陷**：启动后剪贴板历史加载的合并阶段（`merge_loaded_entries`→`restore_loaded_entry`，`src/clipboard/persist.rs`）在主线程逐条解密缓存图片/预览（AES-CTR）并可能重生成预览——冻结时刻的 main-thread sample 100% 在 `apply_clipboard_load_on_main`→AES 路径；本机 30MB/50 个加密缓存文件下，日志实测 worker 启动到 loaded 总耗时 9.3-9.5s（其中主线程合并占大部分，未单独计量），期间主线程不处理 tap 线程已入队派发的输入事件，合成 Tab 全部滞留——导航「冻结在 index 7」只是时间上的巧合，与卡片内容无关。修法已实施（clip-load-offmain）：缓存读取/解密/预览重生成全部挪进 load worker 的单趟分类读取，主线程只剩去重/插入/trim；待 `--full` 验证 panel-action-keys 冻结消失后本条可关闭。**`scrollbar-style-flip`** 已改写并收官（2026-12-06）：macOS 27 实测 legacy 对新进程同样不可达（写入 Always 后新实例 style 恒 overlay），场景改写为「先写偏好再启新实例」+ 不可达时如实 NOT RUN（布局守卫在仍可达的旧系统上完整保留），机制断言（运行中重同步）随前提失效移除。**`switcher-excluded-apps`** 三次失败均非产品缺陷：残留 TextEdit 抢前台（#60 同族）与真实用户活动争前台——第三次复跑（2026-12-06）失败因为场景目标恰好选中用户正使用的 IDE，激活竞争物理不可调和；场景需机器空闲时跑，配置还原 trap 已验证工作正常 | 2026-12-06 全量门禁基线核实；panel-action-keys 已用冻结时刻的 main-thread sample 实锤 | MEDIUM（门禁；剪贴板合并的主线程阻塞本身是真实缺陷，量级随缓存体量增长） | 主线程合并的修复要动剪贴板持久化层的线程分工（crypto 敏感区），属独立改动；scrollbar 改写与 excluded-apps 复跑见各条 | 修复后重跑 `--full`；panel-action-keys 应先验证冻结消失 |
| 99 | `resubmit_pending_image_writes`（`src/clipboard/image_cache.rs`）仍在 apply 回调里同步加密补写——上限 **16 条待写原图**（非一两张），体量可观时仍可能拖慢启动后的首个主线程窗口。clip-load-offmain 设计复审第三轮明确本轮不做、登记跟进；重测时需要附完整 apply 回调耗时的可复现测量命令（`--e2e-state` 或日志计时），而非仅 worker 总耗时 | clip-load-offmain 设计复审 round 3（2026-12-06）约定 | LOW-MEDIUM（启动性能尾巴，量级有界） | 主流恢复路径已完全挪出主线程，16 条上限使残余影响有界；异步化要动写锁与待写表的所有权，是独立改动 | 下次改动剪贴板写入路径或用户授权 `--full` 测量时 |
| 100 | clip-load-offmain 复审 round 2 的三项测试/仪器延后：①异步补写缺少经生产提交路径的回归覆盖（入队后删除同哈希条目、恢复执行时不得补回）——现有测试只覆盖局部条件（过滤/代际/epoch 守卫原语）；②~~`--e2e-state` 缺少「恢复进行中」状态字段~~（已补：`clipboard_load.in_flight`+`sequence`，可区分同一次恢复仍在进行与恢复结束后才处理）；M2 场景断言脚本尚待编写；③迁移测试经 `guard()` 预装会话密钥，未显式验证无密钥路径（实现已改为显式密钥传递，结构性不依赖会话密钥，但缺防回归断言） | clip-load-offmain 代码复审 round 2（2026-12-06），reviewer 判 MEDIUM/LOW，按分诊延后 | MEDIUM（测试覆盖与验证仪器缺口，非生产正确性） | 生产路径的正确性已由静态审查与既有确定性测试覆盖；三项都是测试仪器建设，属评审预算警示的长尾；②本就是用户授权 `--full` 时的前置工作 | 用户授权 `--full` 验证本修复前（②为硬性前置）；下次改动补写提交路径或迁移路径时（①③） |
| 101 | 滚动日志在普通写入/flush 失败后仍 fail-closed：当前实现故意永久停写，因为 `write_all`+`BufWriter` 无法给出已落盘前缀长度，盲重试可能重复字节或破坏记录边界；但 reviewer round 3 收窄指出，若未来能确认是**零字节写入失败**（例如单次 `write` 返回错误且 POSIX 语义保证未写），可以只丢弃该条、保留目标，空间恢复后继续写后续日志 | log-rotation 代码审查 round 3（2026-12-09） | MEDIUM（罕见写入失败后的日志可用性；无越界/无限增长风险） | 安全恢复需要把写入路径改成可精确跟踪进度的单次写/自属故障注入，不能用 `write_all` 的结果猜；这是诊断通道的可用性增强，不是本轮越界缺陷的一部分 | 下次改动 logger 写入层时：引入可注入写出口，补「首次零字节失败后下一条可写且仍受上限约束」的测试 |
| 94 | demo 剪贴板 fixture 的三条生命周期承诺里只有持久化抑制有 M 类断言（`both_save_paths_are_suppressed_while_a_demo_fixture_is_installed`，经抑制计数器断言两条写入路径都命中 guard）：采集抑制分支在 `poll_clipboard` 里（非主线程即跳转返回，无头测试不可达），逐字还原承诺在 `remove_demo_fixture` 里（`debug_assert_main_thread` 且借 `schedule_picker_refresh`），两者都没有断言；reviewer 建议在 `--e2e-state` 暴露 `demo.fixture_active` 等状态字段供 M2 场景断言首步前 active=true、结束后 active=false | demo-fixture-timeline 代码审查 round 1（2026-11-27），reviewer 判为 MEDIUM；按分诊部分延后 | MEDIUM（测试覆盖缺口，非缺陷） | 持久化（最重的隐私承诺）已有最便宜充分断言；采集/还原两分支为直白顺序代码且本轮已经实机观察佐证（日志含 install/restore/finished 全链）；e2e-state 暴露加 M2 场景属测试仪器建设，正是评审预算警示的长尾，且 M2 需用户授权 | 下次改动 demo 播放机械（driver/Shutdown/invoke 路径）或剪贴板采集/持久化时，或用户授权 `--full` 时 |
| 95 | `clipboard.paste` 的合成 Cmd+V 经 `synthesize_paste`（`clipboard/detail.rs`）发出且不带 SYNTHETIC_MARKER：当本应用自己的窗口持有 key（如脚本先 `settings.open`）时，合成键落入本应用，被 demo 的本地输入监视器读作真实输入而自我取消播放（且 Cmd+V 真的进了那个窗口）。已在 AGENTS.md 的 `--demo` 条目记录「paste 需要非本应用的前台目标」作为作者侧约束；根治（demo 的 paste 改走带 SYNTHETIC_MARKER 的 `synthesize_paste_to_pid` 指向录制目标）未做 | demo-fixture-timeline 代码审查 round 1（2026-11-27），reviewer 判为 LOW；按分诊延后 | LOW（dev-only 边缘组合） | 触发需要 paste 与本应用前台窗口的特定组合，文档约束后脚本作者可回避；根治要决定目标 pid 的解析语义（录制时哪个应用是目标），是独立设计 | 下次改动 paste 合成路径（`synthesize_paste`/`synthesize_paste_to_pid`），或有录制脚本实际需要 paste 进真实目标时 |
| 92 | 「预览未显示时外观刷新不取消待打开悬停」没有自动化断言：行为已修（仅可见时才走完整关闭流程），但 `panel::is_visible`/`drop_cached_panel` 经过 `MainThreadSlot`，无头测试在非主线程调用即 panic，而真实覆盖需要一个等待悬停延时中/窗口收集中的真实预览加一次外观切换 | dock-glass-unify 代码审查 round 2（2026-11-25），reviewer 建议补两种情况的断言；按分诊记为延后 | LOW（测试覆盖缺口；修复为单行分支，静态可审） | 无头形式不存在最便宜充分断言；真实覆盖属 M2 打扰且本轮未获授权 | 下次改动程序坞预览的打开/悬停延时路径，或用户授权 `--full` 时 |
| 93 | `--clipboard-blank-text` 诊断开关经共享 `panel_ink()` 泄漏到所有面板（含本次接入的程序坞预览）：开关本是剪贴板对比度测量的仪器，blank 判定应移到剪贴板绘制入口 | dock-glass-unify 代码审查 round 2（2026-11-25），reviewer 提出；按分诊记为延后 | LOW（仅开发开关，无用户影响） | 属测试仪器自身的严谨性，分诊规则明确可延后；移动判定要改剪贴板全部 `panel_ink` 调用点的上下文中继，对比度仪器的行为需要同步重验，超出本次统一任务 | 下次改动对比度测量仪器或 `panel_ink` 时 |
| 90 | 程序坞预览在**外观刷新时处于打开状态**的正确关闭（先走完整 close 流程再销毁缓存面板）没有自动化断言：修复本身是把既有 `hide_panel()` 关闭流程与缓存销毁的组合，关闭流程各步骤（reveal keeper 释放、peek 还原、捕获票据作废）由既有 peek/dock smoke 与 e2e 覆盖，但「外观刷新触发时这套流程确实跑过」这一跳只有静态审查 | dock-glass-unify 代码审查 round 1（2026-11-25），reviewer 建议补断言；按分诊记为延后 | MEDIUM（测试覆盖缺口，非缺陷） | 最便宜充分断言不存在无头形式：reveal keeper 与面板都是 AppKit 对象，断言需要一个真实打开的预览加一次真实外观切换，属 M2 打扰，本轮未获授权；修复本身只是把两个既有已证路径按正确顺序组合，未引入新状态机 | 下次改动 `dock_preview` 的关闭/持留路径或用户授权 `--full` 时：在 e2e 场景里打开预览、触发外观刷新，断言 reveal keeper 释放且 Dock 自动隐藏恢复 |
| 91 | 程序坞预览标题/关闭符号改用 `panel_ink` 后的**像素级对比度**没有验证（含液态玻璃调色板墨迹在调整后玻璃底色上的可读性；规范冲突本身已随两版规范同步实测结论而关闭）：frost 下动态 label 颜色依赖 vibrant appearance 的合成结果，只有颜色对象绑定的静态证据 | dock-glass-unify 代码审查 round 1（2026-11-25），reviewer 建议在受控底图上验证；按分诊记为延后 | LOW（覆盖缺口；liquid-glass 下行为与改前逐色相同，frost 是纠正性变化） | 像素对比验证属于 `panel-contrast.sh` 类 M2 仪器，本轮未获授权；改动本身是把预览对齐到其它浮窗已在用的同一墨迹规范，并非新发明 | 下次改动程序坞预览墨迹/材质，或 `panel-contrast.sh` 扩展到程序坞预览时 |
| 89 | 关闭最后一个窗口时退出应用的**真实界面控件**没有端到端断言：新 M2 运行器 `--smoke-last-window-quit` 驱动共享事务（`close_and_maybe_quit`），并在正反两种情况下分别读两条入口的 `target_for_*`（开关接线因此被覆盖），目标窗口按本次临时文档名绑定、按实例身份清理；该 runner 已获用户授权并经官方 harness 实跑 **PASSED (17 checks)**（2026-11-25，含「同实例两扇窗：关第一扇不退、关最后一扇才退」）。但它没有真的用指针点浮窗卡片关闭按钮 / 按 Backspace，也没有点程序坞预览的关闭按钮，因此「两条挂钩确实调用了共享事务」这一跳只由静态审查覆盖 | quit-on-last-window 代码审查 round 1-2（2026-11-24/25），reviewer 提出；按分诊记为延后 | MEDIUM（测试覆盖缺口，非缺陷） | 真正覆盖它需要一条 e2e/UI 场景：召唤真实浮窗或展开真实程序坞预览、用真实指针/按键点中目标卡片，属于会抢焦点、可能覆盖屏幕的 M2 打扰，本轮未获授权（`--include-*` 由用户决定），而写一条自己没跑过的门禁断言等于把未验证的失败风险转交给用户的 `--full`。共享事务的证据与提交逻辑已由 M1（脚本化证据，含发送出口计数）覆盖 | 下一次用户授权 `--full` 或改动这两条关闭路径（`overlay/card_close.rs`、`dock_preview/mod.rs` 的关闭入口）时：在既有 e2e 场景（`panel-action-keys.sh` 或 `scripts/e2e` 下新增一条）里用真实输入关闭目标应用唯一窗口，并断言 `--e2e-state` 里记录到一次退出请求 |
| 88 | 详情展开日志仍在 Debug 级别记录 `text_bytes`（UTF‑8 字节数）：reviewer round 3 建议改成大小区间，或改用专用诊断开关，因为日志会被「导出日志」带出本机 | detail-expand-latency 审查 round 3（2026-11-23），reviewer 提出 | LOW（分布建议；本轮未采纳，理由如下） | 这是**长度而非内容**，且同一进程在**同一 Debug 级别**已有同类记录（`src/clipboard/monitor.rs:184` 的 `recorded text (N chars…)`），详情面板也把「大小 N 字节」显示给用户；把精确值改成区间会让「正文构建耗时 vs 内容规模」失去自变量，而专用诊断开关是比现有 `--dev-flag` 更大的一块新表面。若日后对导出日志做隐私复审，应连同 recorder 那条一起决定，而不是只改这一条 | 对「导出日志」做隐私复审时，或改动这两条日志中任意一条时：一起改成区间，或一起挂到同一个显式诊断开关下 |
| 87 | 剪贴板详情入场时长的**动画接线**没有断言：单元测试只钉住 `detail_animation_duration(opening)` 的取值（两个方向），如果某一条 `setDuration:` 被单独改回 `ANIMATION_DURATION_MEDIUM`，或两条 `addAnimation:` 漏装一条，M1 仍会通过 | detail-expand-latency 审查 round 3（2026-11-23），reviewer 提出 | LOW（测试强度缺口，非缺陷） | 能真正覆盖它的是 M2：在既有 `clipboard::tests::picker_rebuild_smoke`（`src/clipboard/smoke.rs:2124` 首次展开处）读回 content layer 上两条已安装的 `CABasicAnimation` 并断言时长。本轮未获 M2 授权（`--include-*` 由用户决定），写一条自己没跑过的门禁断言等于把未验证的失败风险转交给用户的 `--full`，因此按仓库规则记为延后而不是补上 | 下一次用户授权 `--full`，或改动 `animate_detail_content`／详情展开 smoke 时：在该 smoke 里断言 transform 与 opacity 两条动画都存在且 `duration == detail_animation_duration(true)` |
| 86 | 剪贴板详情面板的**退场动画仍缺失**（§8 现已把它记录为具名偏差，`#86` 落地后删除那条）：`animate_detail_content(content, false)` 与 `detail_finish_close:` 至今没有调用者，`hide_detail()` 是 `setHidden` + 瞬时收窄 + `rebuild_rows()` | 剪贴板详情展开延迟修复（本任务，2026-11-23），实现期自查（非 reviewer 发现） | MEDIUM（规范与代码不一致；关闭本身不慢，故非本轮阻塞项） | 本轮只把**入场**从 380 ms 降到 175 ms。补退场不是加一行调用：面板收窄是瞬时的，chrome/footer 与列表宽度也是瞬时落位的，单让内容淡出 131 ms 会变成「内容先淡、面板后跳」的两段式；做对必须让窗口 frame、chrome、列表宽度与内容一起动画（`glass::animate_panel_frame` 只解决窗口本身），并引入可取消的延迟收尾状态机（`finishDetailClose:` 的取消路径已存在），属独立改动；且它拟议的退场动画时长是 `animation_exit_duration(ANIMATION_DURATION_FAST)` ≈ 131 ms——注意这是**动画**时长，完整关闭还要叠加布局与收尾，不能当作未来的关闭基线，用户也尚未选择这个取舍 | 用户确认「开/关都要动」时，或下次改动 `hide_detail()`、面板 frame 动画路径、`detail_finish_close:` 时 |
| 85 | Finder 右键菜单多选支持的**真实点击链路没有 A2 验证**：多选 2 个文件 / 1 文件+1 文件夹 / 纯文件夹时菜单是否为 4 条、剪贴板文本（换行、单行、仅摘要、带名）、部分跳过与超限拒绝的 toast，全部只有人工点击才能看到。cua 点不到 Finder 菜单（`finder-click-r1` 已记录：向 Finder 窗口发按键会把菜单关掉），M1 只能覆盖目标规则、格式函数与哈希批次 | Finder 菜单多选实现（自查，非 reviewer 发现） | MEDIUM（验证缺口） | 真机多选右键会在用户桌面上打开 Finder 菜单并写系统剪贴板，属于需要用户在场的 A2 检查；本轮实现期间未获该授权，按分层规则记为 NOT RUN 而不是通过 | 交付时用户在场点一次；或下次改动 Finder 菜单/扩展时，或发布前 |
| 84 | Finder 菜单设置页新加的**上限说明 caption 是否真的可见**没有机器断言：M1 钉住了「该行是 captioned 且 caption 键可解析」，但「可见、未裁切、未被控件遮挡」只有真实 AppKit 视图树能判定，现有 `finder_menu_page_smoke`（M2）没有这条断言 | Finder 菜单多选实现，设计轮 reviewer 要求扩展 M2 smoke | LOW（测试覆盖缺口，非缺陷） | M2 runner 需要图形会话并打开真实设置窗口；本轮未获授权跑 M2，无法在交付前验证断言本身，写一条没跑过的门禁断言等于把未验证的失败风险交给用户的 `--full` | 下一次用户授权 `--full`（或改动 Finder Menu 页/该 smoke）时：在 `finder_menu_smoke::run()` 里断言总开关行的 caption 文本非空、在页面文档内、且不与其控件相交 |
| 83 | Finder Menu 页「扩展状态」行的**颜色**没有任何断言：M1 只钉住「状态 → 色调」（`finder_menu_status_tone`）与描述行携带 `ValueTone::Success`，色调节点到 palette 的 `SettingsTextRole::Success` 是 `apply_value_tone` 里的一行 match；唯一能读到渲染后 `textColor` 的 `settings::tests::finder_menu_page_smoke`（M2）没有断言它，因此「已启用显示为绿色」这一跳没有机器验证 | finder-status-tone 任务，round 1（2026-11-17），reviewer 提出 | LOW（测试覆盖缺口，非缺陷） | 该断言必须写进 M2 runner 才有意义（M1 无 AppKit 标签可读），而本轮未获授权跑 M2，无法在交付前验证断言本身；写一条自己没跑过的门禁断言，等于把未验证的失败风险交给用户的 `--full` | 下一次用户授权 `--full`（或改动 Finder Menu 页/该 smoke）时：在 `finder_menu_smoke::run()` 里按 `finder_menu_status_tone(extension_enabled())` 推出期望文本角色并比对标签 `textColor`，同时覆盖「Success → Neutral 刷新后颜色收回」的用例 |
| 82 | 手势动作弹窗的回归测试只覆盖重建后的文案，不覆盖「动作提交确实产生了重建请求」这一调度链路：`a_re_enabled_row_no_longer_says_it_is_off` 手动改配置后重新生成页面，即使删掉 `apply_row_action_popup` 里的 `rebuild_settings_content_deferred_keeping_scroll` 调用它仍会通过 | 手势列表恢复可编辑审查，round 6（2026-11-10），reviewer 提出 | LOW（测试覆盖缺口，非缺陷） | 调度发生在 AppKit 回调内部，要断言它需要为 `PENDING_PAGE_SCROLL`/重建队列造一个可从单元测试注入的观测口（或把动作提交抽成纯函数再断言其返回的副作用），属于测试基建改动，且该缺陷形态（标签与配置不同步）已由页面重建这一机制整体兜住 | 下次改动 `rebuild_settings_content_deferred*` 的请求/仲裁结构（`claim_rebuild_slot` 一带），或给 settings 动作回调补可注入的副作用观测口时一并补 |
| 81 | `settings_layout_smoke`（M2）在本分支剩余 1 条断言不过：General 页首个 section heading 的 ink 间距测得 **4.25pt**，token 是 5.75pt，容差 ±1.0 → 差 1.5 失败。`settings_layout_smoke_under_reduce_motion` 同因。**master 上同一对测到 4.75pt**（差 1.0，刚好在容差边缘通过） | ui-data-decoupling 全量门禁（2026-11-04） | MEDIUM（容差边缘，未确认为真实视觉回归） | 已排除：卡片顶边与标题框底的偏移在两棵树上都**精确等于 +4.00pt**（`SETTINGS_SECTION_CARD_GAP`）；标题 label 的类、字体、字距、角色、父视图与 `add_header` 实现逐字节一致；文档都是 flipped。剩下唯一差异是**绝对 y 的像素栅格对齐**：本分支该标题落在 `y=989.00`（2x 下 1978.0，整数设备像素），master 落在 `y=971.60`（1943.2，非整数）——采样器按设备像素读 ink 边界，取样到同一字形时相差半个像素即 0.25pt，两次相差 0.5pt。**我没有调容差让门禁变绿** | 下次该 smoke 的采样器改进时（例如按 backing scale 四舍五入扫描框并同时回报像素误差），或下一次该页顶部间距实际变化时 |
| 80 | 交付说明需要更正一处：**页面自画行确实会进设置搜索索引**。部分行由页面显式登记（`record_settings_search_row`：Mouse 的 device / scroll mode / line count / smooth preset / 四个滑杆、Clipboard 的录制器与条数上限等），其余由 `sweep_unindexed_rows` 在搜索激活时按 canvas 行补扫（未登记的行走文本 + 所在 card 标题）。第 19 轮审查指出我把「保留既有搜索能力」说成了「新需求」，交付说明按此更正；搜索代码本身本轮无回归 | ui-data-decoupling 交付前，2026-11-04 | LOW（说明性） | 已在交付说明中更正如上；无代码改动 |
| 79 | 设置页解耦的两处已知边界仍未闭合：(a) **整套 M2 未运行**（`scripts/gate.sh --full` 需打扰授权），因此 About 更新流的真实展开/收起几何、`migrated_pages_render_smoke` 之外的 smoke runner 与 e2e 都没有运行验证；(b) `control_field_of` 的指针回退仍需要——页面用 `PageHooks` 自己画的控件是真实控件、走 `handleControlChanged:`，但不是被描述的行、不进 `ControlTable`；(c) Mouse 页的六行仍由 hooks 画，因为它们的值按设备解析且滑杆是小数，而 `apply_control_update` 用 `setIntegerValue` 写滑杆 | ui-data-decoupling 分支交付时，2026-11-04 | MEDIUM（交付范围，非缺陷） | 三者都是**如实记录的边界**，不是隐藏的缺口。下次在该模块动手时：(a) 由用户授权后跑 `--full` 并把失败项修掉；(b) 为 hook 画的控件补一种登记方式（让页面把 `ControlId` 交给 canvas），然后删掉指针回退；(c) 让 `apply_control_update` 支持按 `ControlKind` 选择 `setDoubleValue`/`setIntegerValue` 后，把 Mouse 的六行改成描述行 |
| 78 | `scripts/r2-publisher-selftest.sh` 在**嵌套 worktree 里**稳定失败，且另有一处与嵌套无关的 **/tmp 符号链接**失败 | ui-data-decoupling 分支收尾时的 M1 门禁，2026-11-04 | MEDIUM（环境阻塞，非代码缺陷） | 两个独立的放置问题，都**已定位并验证**：(1) 嵌套路径 `/Users/ceres/RustroverProjects/oh-my-tab/.agents/worktrees/ui-data-decoupling/tools/r2-publisher` 会被父工作区 `Cargo.toml` 的相对 `exclude = ["tools/r2-publisher"]` 漏掉，cargo 报 "current package believes it's in a workspace when it's not"，2 项失败；(2) 把 worktree 放到 `/tmp` 下的那次运行同样 2 项失败，但原因不同：cargo 把路径规范化成 `/private/tmp/...` 而 selftest 用原样路径比较，1 项失败。**验证**：把同一个 HEAD（99057d6）检出到 `/Users/ceres/omt-m1-check`（仓库目录之外、非符号链接）后，`scripts/gate.sh` 全绿 **PASSED**（selftests/fmt/check/clippy/release-check/cargo-test/m1 全部 PASSED），证明失败完全来自 worktree 放置而非分支代码；本分支从未改动 `tools/` 或 `Cargo.toml`（`git diff master..HEAD -- tools/ Cargo.toml` 为空） | 下次在非嵌套、非符号链接路径的 checkout 上跑 `scripts/gate.sh` 时复核；修 `exclude` 模式是独立任务 |
| 77 | `window_collector::collect_windows_smoke`（M1 smoke runner）在当前机器上稳定失败：`expected >=2 windows, got 0`，判为 NOT RUN（panic） | 设置页解耦实现（ui-data-decoupling 分支）收尾时的门禁，2026-11-03 | MEDIUM（环境阻塞，非代码缺陷） | 判定为环境条件：同一条命令在**父工作树**（bd64dc1 基线，无本分支改动）上以完全相同的方式失败两次（`smoke-result: NOT RUN the runner panicked`），且 AX 窗口清单返回 0 条——本机当时有另一个 dev 实例（`/Users/ceres/RustroverProjects/oh-my-tab/dist/Oh-My-Tab-Dev.app`，pid 76963）持有单实例锁并占用前台。按仓库规则该 runner 输出 NOT RUN 而非通过，门禁因此不是全绿 | 下次在无其它 oh-my-tab 实例运行时重跑 `scripts/gate.sh`；若仍失败，则转为真实缺陷排查（AX 权限或窗口清单） |
| 56 | `scripts/e2e/panel-contrast.sh` 没有对剪贴板选项菜单行做像素对比：全授权 A2 中 8 组 filter-row 检查均因 popover 关闭而 NOT RUN | 剪贴板选项菜单材质审查，round 1，2026-10-24 | LOW（覆盖缺口） | A1 已在菜单新建和 live material rebuild 后检查 liquid-glass、frost、opaque 下 label/count 的 AppKit `textColor`，但这只证明颜色对象与材质绑定，不证明真实合成后的像素对比。`panel-contrast` 现在将缺少菜单行报告为 NOT RUN，不再把部分场景算作通过；本任务不扩大到改造截图采样器 | 下次改动菜单行墨迹/材质，或 `panel-contrast.sh` 能在同一 launch 打开菜单并采到其实际行框时 |
| 40 | `scripts/e2e/panel-edge.sh` 的 check 3（material blur）**结果不可判定**：仪器返回 rc=5 `class=unobservable / reason=bands-disagree`，高低位带的读数无法归类 | 架构/性能审计（arch-perf-audit），2026-10-17 实跑 | MEDIUM（既有不可判定结果） | **证据**：改动前 HEAD=`24e9529` 上单独运行该场景得到相同失败，失败输出为 `carrier-on class=unobservable hf=0.214 lf=0.077 ... reason=bands-disagree`，启动 build-version 由进程自报为 `20261017140350`；带本次改动时为 `20261017140829` / `20261017141602`，结果一致。这只能支持「基线也失败」，**不能证明根因在测量仪器**——根因待查。按仓库规则「不能判定的门禁不算通过」，A2 因此不是全绿 | 排查面板材质/毛玻璃渲染或截图测量仪器时，或该 check 再次阻断 A2 全量门禁时 |
| 34 | 设置写入路径（`settings/dispatch.rs`）对整份 `Config` 做三次 clone：`old_cfg`、`cfg`、写回时的 `*w = cfg.clone()`。一次 checkbox 切换会复制 `Vec<KeyBinding>`、多组 `ThemeColors` 与 mouse profiles | 架构/性能审计（`arch-perf-audit`） | LOW（用户交互频率，非热路径） | 试做的「把最后一次写回改成 move」并不成立：`apply_config_change(&old_cfg, &cfg, ..)` 在写回之后还要借用 `cfg`（dispatch.rs:1076-1081），保留副本后收益归零。要真正减少复制需要重排写入/应用的所有权顺序，没有测量收益支撑 | 下次改动 `settings/dispatch.rs` 的写入与应用顺序时，或一次设置变更的耗时可测时 |
| 35 | `card_signature`（`overlay.rs:284`）为每张卡 clone `app_name`/`window_title`/`icon_path` 三个 String 并存入 `CARD_SIGNATURES` | 架构/性能审计（`arch-perf-audit`） | LOW（影响待测） | 这些副本可能承担「签名即当时值」的快照语义（卡片复用判定依赖它），直接改成 `Arc<str>` 或哈希前须先确认频率与复用收益；未测量前不改 | 下次改动卡片复用判定或 `CARD_SIGNATURES` 时，或 summon 耗时可测时 |
| 36 | `refresh_highlight`（`overlay/cancel.rs:494`）对所有卡片无条件发一串 msg_send（border/background/shadow/hidden/frame），选中态未变时也做 | 架构/性能审计（`arch-perf-audit`） | LOW（影响待测） | 那些无条件重置同时在清理**复用卡片**的旧装饰（L532-535），是正确性的一部分。改成只处理脏卡必须同时保留一个显式的全量失效入口（主题/布局变化时），否则复用卡片会继承上一次的样式。未测量前不改 | 下次改动 `refresh_highlight` 或卡片复用路径时 |
| 37 | `theme::resolved_is_dark()` 在 `theme=auto`（默认）下每次调用都分配一个 CFString 并查 `NSUserDefaults`，全库无缓存 | 架构/性能审计（`arch-perf-audit`） | LOW（收益未测） | 系统主题通知链已存在（`lib.rs:3150-3179`），加缓存会引入失效面；`panel.rs:808` 的调用只在面板可见且有内容的分支内，原来的「每秒 60 次」判断是错的。先测量再决定 | 有主题切换相关的用户报告，或 `rebuild_badges` 的耗时可测时 |
| 38 | 剪贴板搜索每敲一字（50ms 去抖后）走 `rebuild_rows()`，先把所有行 `removeFromSuperview` 再重建 | 架构/性能审计（`arch-perf-audit`） | LOW（影响待测） | 文件里已有 `sync_visible_rows()` 增量路径，但它按**显示索引**复用具名行；搜索会改变索引→记录的映射，直接套用会显示旧内容。要复用须重新设计行身份与失效条件，属于独立改动 | 下次改动 `clipboard/detail.rs` 的行复用或搜索路径时 |
| 39 | `config.rs` 一个文件承担六种职责：schema、Default、迁移、validate/merge_valid、原子写、`CONFIG` 全局与持久化 worker | 架构/性能审计（`arch-perf-audit`） | LOW（维护性） | 审查者同意可分离为「模型/校验」与「存储/发布」，但前提是不改配置兼容性、逐字段回退与持久化顺序；与本轮的性能修复无关，不应捆绑 | 下次改动 `config.rs` 的持久化或迁移逻辑时，单独作为维护任务 |
| 33 | `scripts/lib/dev-lock.sh` 的锁文件只写自己的 pid 与时间戳，没有 run-id 归属字段，于是 `dev-restart.sh` 替换另一个 worktree 的实例时只能报出 worktree 路径，报不出是哪一次运行 | PeachPic 工作流借鉴，实现审查 R1–R3 | LOW（归属粒度） | 接管已经被报告（`pid N from <worktree>`），用户能判断哪个 checkout 被替换；补 run-id 要在锁文件格式里加字段并处理并发写，属于另一个改动。R3 明确判定不为此扩展实例协议 | 下次改动 `scripts/lib/dev-lock.sh` 的锁文件格式，或有多个 worktree 同时跑开发版并需要区分是哪一次运行被替换时 |
| 57 | `ThreadSafeCf` 的注释承诺「只对经审计的 CF 类别实现，新增实现前先审计」，但唯一实现是 `impl ThreadSafeCf for c_void` 通配，类别区分在类型层面不存在 | main-thread-safety-hardening，design R1 发现 3，2026-10-25 | LOW（抽象设计；当前爆炸半径小） | 三个使用点（`window_collector/raise.rs:369` 的 12 个 CFString 窗口字典键、`thumbnail/blank_frame.rs:24` 的 `CGColorSpaceCreateDeviceRGB`、`thumbnail/pregen.rs:69` 的 `make_nsstring` 通知名）**都是程序自己创建的 +1 不可变对象，不是系统常量**——原方案按「常量所以安全」分类，被审查判定为事实错误后撤回。按真实类别（`OwnedImmutableCfString` / `OwnedImmutableColorSpace`）收紧类型边界有价值，但收益只是把注释变成类型约束，不影响任何运行期行为 | 下次改动 `ffi.rs` 的 `RetainedCf`/`ThreadSafeCf`，或新增第四个 CF 静态时 |
| 67 | `keystroke_display::tests::panel_creation_and_badge_layout_smoke` 在 `[keystroke_display] enabled = false` 的机器上必失败，而错误信息不指向这个原因 | 剪贴板详情审查（round 2），2026-10-29 | MEDIUM（门禁读数误导） | **实测**：该 runner 从不调用 `keystroke_display::start()`，而它的安全输入检查走 `enqueue` → `is_active()`（`keystroke_display/mod.rs:150-152` 在未激活时直接 return），于是 `smoke_preview_keeps_security_state` 读到 `paused=false` 而失败，输出只剩一句「panel glass, sizing, or grip behavior failed」。把该机器配置改为 `enabled = true` 后同一二进制立刻 PASSED（已还原）。这是「一条与环境相关、但报错读起来像产品缺陷的失败」，不在本次剪贴板改动范围内；`which:` 行已补齐 `settings`/`preview`/`dev_only_material`，先让根因可见 | 下次改动 `keystroke_display` 的 smoke runner，或 A1 再次因它变红时 |
| 68 | `clipboard::tests::picker_rebuild_smoke` 失败：`the header must carry the three orbs (options, pin, pause); got []`（`src/clipboard/smoke.rs:1155`，exit 101） | 剪贴板详情审查（round 6），2026-10-29；2026-11-01 由 settings-section-gap 任务补入完整证据 | LOW（既有缺陷，非本次改动引入） | 该 runner 起初被记为“只失败过一次、此后不能再现”。2026-11-01 它每次都会复现：`scripts/gate.sh --full --include-focus` 里 FAILED，单跑 `cargo test --lib clipboard::tests::picker_rebuild_smoke -- --ignored` 同样 FAILED。已对照：把 `src/settings/` 的全部改动 stash 回 HEAD 后，同一断言以相同方式失败（`got []`，0 对 3），因此与本轮设置布局修复无关。完整错误与复现条件见本行；它阻止完整门禁通过 | 修 `src/clipboard/smoke.rs:1155` 的 header orbs 装配；修复前完整门禁 `--full` 的结论必须写 FAILED，不能写通过 |
| 58 | 设置项的「触发标志 → 就地回填控件」一致性没有机器可检的断言：`needs_in_place_control_sync`（`runtime_config.rs:75`）列的 flag 与 `refresh_switcher_keystroke_and_mouse_controls_from_config`（`settings/dispatch.rs`）实际回填的控件靠人工对应 | main-thread-safety-hardening，design R1 发现 7，2026-10-25 | MEDIUM（覆盖缺口） | 原方案提议读源码文本扫描，被审查判定**方向错误**：从未列出的 flag 出发，漏加触发项时它根本不进扫描集合——正好抓不到 `show_app_name_in_cards` 那次漏加；且分组 flag 与控件并非同名一一对应，「找到名字」也不等于「回填对了」。正确做法是先建独立的预期映射，并证明删除触发项、删除回填、只留注释三种情况都会失败，属于独立改动 | 要机器化就需要独立映射表时，或再次出现「页面刷新了除新行以外的一切」的缺陷时 |
| 59 | 主线程断言改为所有构建生效后，若仍存在未扫到的后台借用，release 会在该点 panic；本任务无法证明不存在这类冷路径 | main-thread-safety-hardening，review R1，2026-10-25 | MEDIUM（覆盖缺口） | 实施前的只读审计覆盖了全部 86 个构造点（全是 `static`/`LazyLock`）、确认 `lock()` 是唯一借用入口，并确认唯一已知历史越界（`settings/mapping.rs` 的 `notify_main`）在本次之前已修复且有回归测试。但审计是静态的：只在特定用户操作下才走到的后台路径，A1 与单元测试都覆盖不到 | 任何一次 release 构建的 panic 日志出现「touched off the AppKit main thread」，或新增后台线程访问 UI 注册表的代码时 |
| 60 | A2 场景之间**互相干扰**：`panel-action-keys` 要求 TextEdit 未运行（`TextEdit is already running; quit it first`，它要在 Cmd+H 里隐藏整个 app），`switch-basic` 的 `pre_active` 会因为前一个场景留下的 TextEdit 而变空，于是 `recorded the frontmost app before driving` 失败（该断言的存在理由正是防止「确实换了」变成空断言） | main-thread-safety-hardening，A2 全量实跑，2026-10-25 | MEDIUM（门禁） | 同一批 16 个场景连跑时，这两个因为前序场景留下的 TextEdit 失败；退出 TextEdit 后单独重跑各为 `panel-action-keys: PASS`、`switch-basic: PASS (9/9)`。这是场景之间的状态泄漏，不是被测代码的缺陷：聚合入口 `run-all.sh` 只在**场景内部**要求 helper 自清理，没有规定一个场景给下一个场景留下什么外部 app。修法要在 `run-all.sh` 或 `/scripts/lib` 里加一个「场景结束后退出它启动的 app」的统一钩子，属于独立改动 | 下次改动 `scripts/e2e/run-all.sh`、`scripts/lib/*` 的场景 helper，或再次出现 A2 连跑时某个场景因前序残留而失败时 |
| 1 | 跨桌面最小化窗口：没有 A2 场景端到端断言其恢复路径 | 功能审查，R9–R12 | MEDIUM | 该路径存在，且当前桌面已由 A1/A2 覆盖；跨桌面变体需要第二个桌面加一个最小化窗口，场景无法确定性地搭出这个状态 | 下次改动 `raise_other_desktop_window` 或最小化恢复路径时 |
| 2 | 同一 app 在两个桌面上都有窗口：没有 A2 场景 | 功能审查，R9–R12 | MEDIUM | 需要该 app 在每个桌面上各拥有一个窗口；frame 级的 `ax_published_pids`/`ax_recovered_pids` 证据只能让既有场景不在它上面误报失败 | 下次改动跨桌面收录逻辑时 |
| 3 | 一个真实第二窗口，其桌面自本进程启动后从未被访问过，会一直隐藏 | 微信重复项修复 | LOW（已接受的取舍） | 隐藏它正是消灭那个死重复卡片的手段；该桌面被访问过一次后窗口就会出现 | 有用户报告跨桌面窗口丢失时 |
| 4 | 一个 app 的 `kAXWindows` **和** key/main 槽都为空时会被直接拒绝，于是它在另一个桌面上的真实窗口也保持隐藏 | 微信重复项修复，后又被 Stats 修复进一步收窄 | LOW（已接受的取舍） | 在该状态下没有任何信息能把真实窗口与已关闭的菜单栏面板区分开，而两种错误答案都比隐藏更糟：收录 CG 条目会让 Stats 已关闭的「组合模块」面板作为死卡片出现在屏幕上，而一次失败的*查询*（另一种状态）会对可见窗口保留回退 | 有用户报告某个对 AX 完全无响应的 app 的跨桌面窗口丢失时 |
| 6 | 用合成 Dock 滑动实现瞬时且尊重菜单栏的 Space 切换（BetterCmdTab） | 改进候选 | —（优化） | 已移植并实测 2026-10-07：三阶段手势（`CGEvent` 字段 55/110/123/124/129/130/132）在普通进程和 app 进程内都能成功创建并投递（`delivered=true`），但在 macOS 26 上两种情况 Space 都**不动**。参考实现还安装了滑动抑制事件 tap，并把该功能置于其 `instantSpaceSwitch` 偏好之后，所以事件序列本身并不是完整机制。探针保留在 `--space-swipe=left\|right`（`src/space_swipe.rs`）后面，供下次尝试 | 跨 Space 动画过渡被报告为太慢时，或抑制 tap 的交互被搞清楚时 |
| 10 | 缩略图卡片尺寸仍会在窗口**数量**跨过阈值时跳一档，而一套远比基准比例宽的窗口在所选尺寸下可能需要滚动行 | 用户报告，2026-10-07 | LOW（已记录的取舍） | 用户选择暂时保留现行为并记录下来：`docs/design-style{,-en}.md` §9 陈述该策略，`docs/developer-notes{,-en}.md` 陈述机制，含可复现的日志行 | 尺寸跳变再次被报告时，或下次 overlay 布局改动时：(a) 在降档前优先选择溢出最多只多一行 teaser 的最大档位，(b) 平滑数量阈值（增加档位，或以行数为锚）。**（c）已完成**：用户手选的缩略图尺寸下拉（2026-10-07）消除了顺序依赖，`auto` 现在只按数量和最宽卡片估算行数 |
| 18 | **位于另一个桌面上的**全屏窗口没有端到端卡片断言（其 `fullscreen` 标志与 `window_server` 来源） | 状态解码审查，R1–R3（本次） | LOW（覆盖缺口） | 跨桌面状态断言现已落在 `scripts/e2e/space-desktops.sh`（minimized/fullscreen/sources/`ordered_in`/`ax_pairing`/原始行字段，PASS 2026-10-08），并且 `0x20` Space 掩码已在本机通过对一个离屏窗口切换 `AXFullScreen` 得到验证；仍然缺的是一个把窗口放进全屏 Space *并*断言其卡片 fullscreen 标志的场景（本 app 无法把自己的探针窗口全屏，所以场景得去驱动另一个 app） | 下次改动 `space-desktops.sh` 或 `window_state.rs` 时 |
| 19 | 各 A2 场景对切换器组合键的取法不一致：`space-desktops.sh` 现在从 `keyboard.modifier` 推导，但 `tab-repeat.sh` 硬编码 Command+Shift+Tab，`switch-basic.sh` 默认 `cmd+tab` 而不读配置 | 跨桌面状态审查，2026-10-08 | MEDIUM（测试工具） | 两个场景在配置为 Command 的机器（本机）上都通过，且共享的 `scripts/e2e/lib/hotkey.py` 回归用例已覆盖该映射，所以这是一致性修复而非坏掉的门禁 | 下次改动其中任一场景时，或套件首次在有 `option` 配置的机器上运行时 |
| 11 | 设置控件写配置这条路径（任何下拉，包括缩略图尺寸）没有 A 层覆盖 | 本次 | LOW（覆盖缺口） | app 的自绘 select 需要真实鼠标按下才能打开菜单，没有场景驱动它；读方向（config -> 弹窗）与映射已覆盖，写方向只有代码审查 | 当某个 smoke 能在抑制持久化的前提下驱动控件时，或其中一次写入坏掉时 |
| 61 | About 页内嵌更新面板**内部**的顶部留白没有随动作带一起调整：面板内容仍按原 640pt 窗口坐标的内边距渲染，只是整块现在从分割线正下方开始（原先隔着被隐藏的 38pt 按钮块） | about-update-action-band，design R2 MEDIUM #2 / code review R1 | LOW（范围收缩） | 设计复审要求本次保留面板渲染结构，只让位置与 host 消耗高度一致推导，以免把 190/250pt 面板与发布说明滚动区的既有布局一起重写；动作带与面板的**位置**关系已由 `settings_layout_smoke` 覆盖，面板**内部**间距没有断言 | 下次改动内嵌更新面板内容、发布说明区或 `render_target`/`add_control` 坐标换算时；按「内嵌态顶部间距由动作带度量推导」实现并补真实视图断言 |
| 62 | `scripts/e2e/settings-layout.sh`（About 页行距与文档高度）在本次改动中 **NOT RUN**：该场景声明抢焦点（用 `--open-settings=` 把设置窗口置前），gate 的 a2 默认跳过，向用户请求同意时询问超时 | about-update-action-band，code review R1 | MEDIUM（验证缺口） | 本改动改变 About 页文档高度（卡片 +18pt），该场景正是钉住「文档高度=内容+内边距」与行距约定的地方；A1 已覆盖动作带几何、分割线与面板接管，但覆盖不到这条 | 下一次取得焦点同意时，或发版前；命令 `scripts/e2e/settings-layout.sh`（或 `scripts/e2e/run-all.sh --include-focus`） |
| 63 | A1 的 `keystroke_display::tests::panel_creation_and_badge_layout_smoke` 在 HEAD 上就失败（子进程 `--smoke-keystroke-display-panel` 返回 false，`settings_button_valid` 或 `preview_valid` 之一），不是本改动引入 | about-update-action-band 期间观察到的基线失败 | MEDIUM（门禁） | 用 `git stash` 收回本次改动后重建并运行同一子进程，HEAD 同样 exit 1；本任务范围是 About 页动作带，不应顺手改按键显示面板 | 下一次动 A1、按键显示面板或 `smoke_panel_runner` 时；复现：`cargo build && target/debug/oh-my-tab --smoke-keystroke-display-panel`（exit 1），或 `scripts/gate.sh --tier=a1` |
| 64 | Finder 扩展更新后自动恢复：**Sparkle 真实安装路径未端到端验证**（本机没有真实更新可装；已由 dev 渠道验证"记录事务 → 新进程读取 → 判定"的链路，判定为 Discard 因为替换后扩展仍启用） | finder-ext-election，实现 R1 | MEDIUM（验证缺口） | 没有可控的 appcast/更新包，无法在不发布的前提下走一次真实 Sparkle 安装；dev 替换路径已证明事务记录与启动判定，但 Sparkle 的 delegate 钩子在真实安装里是否触发属于未验证 | 下一个发布周期装一次真实更新时，或搭建本地测试 appcast 做一次隔离安装时 |
| 65 | Finder 扩展更新后自动恢复：**"恢复分支"未在 A2 里执行**（需要用户同意改变本机选举，并且替换后扩展确实处于关闭状态；本机实测替换后系统很快又报告已启用） | finder-ext-election，实现 R1 | MEDIUM（验证缺口） | A2 场景会写本机选举，需用户同意；且"替换后扩展处于关闭"是时序相关，未触发时应记 NOT RUN 而不是通过 | 下一次取得焦点/系统状态同意时，或复现"更新后扩展被关"的机器上 |
| 16 | 按键显示 HUD 保留其原生窗口阴影，而不是共用的 elevation 载体 | 面板描边/elevation 改动，2026-10-07 | MEDIUM（已记录的决定） | 它被放在距可见边缘 `PANEL_EDGE_MARGIN`（18pt）处，而 `high` 级阴影需要 64–76pt 的窗口内边距；实测 AppKit 随后会把加了内边距的窗口约束回可见区域，面板会移动 26pt，这也会改变已保存的 `keystroke_display.position` 的含义。给 HUD 加阴影本身就是一个摆放决定（向内移，或按所贴屏幕边缘逐边加内边距），不是第二个 elevation 级别 | 下次改动按键显示的摆放或已保存位置时，或 HUD 的原生阴影被报告为其它面板已关掉的那种深色外圈时 |
| 17 | `liquid-glass` 面板描边由共享装饰视图绘制，因此与玻璃自身的边缘高光并存 | 面板描边/elevation 改动，2026-10-07 | LOW（观察） | 在 picker 上实测：该描边为 1pt、使用 `card_border` 色调，画在面板自身的边缘，其它都没变；`.regular` 玻璃上的双重边缘尚无报告也未被实测为缺陷。文档 §3.4 规定描边是跨材质的一条视觉契约，所以按材质开例外就必须是有文档的例外 | 玻璃边缘看起来像两条边时，或下次改动玻璃样式/着色时 |
| 12 | ~~一个原点是当前桌面的全屏窗口，会从该桌面的卡片中丢失~~ **2026-10-07 关闭**，由基于位置的契约解决：无论切换状态如何，每个全屏 Space 的窗口都被收录，所以既不会因原点缺失、也不会因纯 CG 门禁旧的 `OtherDesktop` 要求而被隐藏（`space-desktops.sh` 钉住了它：「开关关闭时全屏窗口仍是一张卡片」） |
| 13 | `scripts/e2e/space-groups.sh` 在本机无法运行：它的 `ctrl+left` 步骤需要一个已绑定的「向左/右移动一个 Space」快捷键，而 79/80 号键处于启用但未分配按键的状态 | 本次 | LOW（环境） | 该场景是焦点场景（`run-all.sh` 除非加 `--include-focus`，否则跳过）；它覆盖的原点逻辑已由 A1 单元测试断言，其全屏阶段被跑过一次（它识别出了原点并列出了全屏窗口） | 存在 Space 切换快捷键时，或该场景改用其它方式切换 Space 而被重构时 |
| 14 | `scripts/e2e/space-desktops.sh` 按启发式挑跨桌面目标，因此可能落到 app 还无法收录的窗口上（即已记录的「本进程内未访问过的桌面」收窄），从而报告某阶段未运行 | 本次 | LOW（测试工具） | 该场景现在会过滤到 app 在那里没有窗口的普通另一桌面，并连同已收录卡片报告 NOT RUN，而不是误报 FAIL；改为从已收录的其它桌面卡片本身挑目标需要重构场景 | 下次触碰该场景时，或某个目标选择掩盖了真实的收录回归时 |
| 15 | ~~全屏原点由当前 Space 邻接关系推断，因此 Space 列表重排后会把该 Space 归到错误的桌面~~ **2026-10-07 关闭**：原点不再参与收录（契约读窗口所在位置），错误的关联不再能隐藏或错放卡片；该推断保留为 e2e 诊断，`a_reordered_space_list_groups_by_adjacency` 仍钉住它报告的内容 |
| 9 | `space-desktops.sh` 的截图资格检查在 summon frame 早于缩略图 workset 发布时报告 NOT RUN | 本次 | LOW（测试工具） | 该检查是诚实的（NOT RUN，绝不误报 PASS），重跑即通过；改成等待 workset 发布属于测试工具打磨 | 下次改动该场景时 |
| 8 | 配置变更在途失效没有多线程交错断言 | 功能审查，R9 | LOW | 该行为已端到端断言（A2 关/开）；交错需要一个确定性的钩子 | 下次改动 `runtime_config` 失效逻辑时 |
| 20 | overlay 的 `performKeyEquivalent:` 覆写没有调用 `super`，因此不会把未被认领的 key equivalent 转发给下层视图树 | 面板动作键审查，R3 | LOW | 目前没有 overlay 子视图消费 key equivalent，所以转发路径没有可观察效果；等某个子视图需要时补上是两行改动 | 下次改动 overlay 视图树时，或第一个想要 key equivalent 的 overlay 子视图出现时 |
| 22 | 对返回保存确认弹窗的 app 按 Cmd+Q：面板只在动作后 750ms 的 `ACTION_FOCUS_WINDOW` 内保持自身打开，所以一个需要更久才获得焦点的对话框仍会让它关闭 | 面板动作键审查，R4 | MEDIUM | 该保护覆盖动作立刻引发的焦点转移；覆盖延迟发生的转移意味着把抑制挂到目标生命周期（`NSApplicationDidTerminate`）或真正的 key window 变化上，而不是一个截止时间，那是输入路径上的新仪器。该 A2 场景不发送 Cmd+Q，所以这条路径无论如何都未被断言 | 下次改动面板焦点保护时，或首次报告退出确认框存在时面板却关闭时 |
| 21 | ~~面板动作键的 A2 场景尚未运行~~ **2026-10-14 关闭**：经用户同意运行；连续两次 PASS，每次都打印其证据（受控目标 pid、卡片数 15→13、sticky 在释放期间保持、esc 清除声明）。它发现了一个真实缺陷并已修复：Cmd+H/Cmd+Q 会改变最前台 app，使这个非激活面板 resign key 并关闭——与承诺的「面板保持打开」相反。`action_owns_focus` 会为该特定 resign 抑制 750ms，`overlay::panel_keys::tests::a_panel_action_owns_only_the_resign_it_causes` 同时钉住该抑制及其过期 | — |
| 21 | 一次 `--smoke-*` 启动会留下它按进程创建的临时目录（`$TMPDIR/oh-my-tab-clip-images-smoke-<pid>`）：各 runner 通过 `process::exit()` 退出，没有东西清理它 | smoke 隔离任务，审查第 2 轮，2026-10-11 | LOW（临时文件） | 自粘贴板门禁之后，一次 smoke 启动只能写入它自己的合成条目，所以这些目录是垃圾而非用户内容，审查员也将自动清理评为非阻塞；一个必须在每条 `process::exit()` 路径上都运行的清理（20 个 runner 加崩溃路径）会是一个新的、容易做错的仪器 | 下次改动 `clipboard::smoke` 或 `monitor::start` 时，或临时目录堆积被报告时（2026-10-11 实测：60 个目录、30 MB，含修复前那些曾记录真实粘贴板内容的运行——已手工删除） |
| 22 | picker 头部其余静态墨迹（搜索框、角落关闭按钮、过滤药丸、页脚图例）在 picker 窗口被复用且主题变化时不会重绘 | 剪贴板齿轮/拖拽审查，R1（finding 6） | LOW | 齿轮和拖拽把手在 `apply_theme` 里被修是因为那次改动新增了它们；其余早于它，重绘整个头部是另一件事（头部只构建一次，今天只有页脚和清除动作会重建） | 下次改动 picker 头部样式时，或首次报告明暗切换后头部颜色陈旧时 |
| 23 | `scripts/e2e/panel-edge.sh` 在本机失败（检查 1–3 是基于截图的描边/阴影/材质模糊测量），且在 HEAD 上以同样方式失败，因此默认 A2 聚合目前报告一个与被测改动无关的 FAIL | 剪贴板齿轮/拖拽会话，2026-10-12 | MEDIUM（门禁） | 失败是环境性的且早于本工作：在 HEAD 的干净 `git worktree` 中验证过，同样的三项检查以相同输出失败，而其它每个场景都通过。诊断它需要当前会话无法控制的显示/背景设置（这些检查比较白色/灰色背景截图），那是独立任务 | 下次面板描边/elevation 或背景截图路径改动时，或有一台截图环境已知正常的机器能跑它时 |
| 24 | 存储提示的「按状态决定动作」规则、清除事务的完成边界，以及清除的保守校验都没有 A 层断言 | 剪贴板阻塞提示任务，设计轮 1–6 + 实现，审查轮 1–3，2026-10-12 | MEDIUM（覆盖缺口） | 用户明确要求本轮不加新测试，审查员确认该例外由用户给出（不是审查员）——修复本身并未延后。替代现状：分类器是纯函数（`notifications::storage_action_key`），每个界面都在 `--e2e-state` 的 `clipboard_notice` 中报告它*实际*应用的动作（`grant`/`clear`/`hidden`/`absent`/`unset`），既有 smoke 只覆盖 `Unavailable` 路径的按钮标题/选择器（`--smoke-clipboard`）与 `Ready` 下 About 行的重绘 | 下次改动 `clipboard/notifications.rs`、清除事务（`clipboard/storage.rs`、`clipboard/persist.rs`）、设置横幅或 picker 空状态时——或首次报告动作错误或失效时。最省的断言：(a) 纯函数——四种阻塞原因对应 `ClearAndRestart`，仅 `Unavailable` 对应 `GrantKeychain`，`PurgePending`/`Ready`/`Uninitialized` 对应 `None`；(b) smoke——停在一个阻塞状态，断言面板按钮的标题+选择器与横幅的 `clipboard_notice` 值；(c) 完成边界——用清除首次 bump 产生的 generation 捕获一个加载结果，然后断言 `apply_load_outcome` 在边界推进 generation 之后丢弃它（`apply_stale_load_for_tests` 这个形状已存在）；(d) 清除校验——一个存活的普通文件和一个不可读的缓存条目各自让事务保持未完成，而一个已确认的非文件对象（测试模式的 `history` 子目录）不会；(e) 密封缓存探针——不可读条目或符号链接回答「未知」（不创建密钥，也不自动隔离：`Blocked`，而非密钥永久丢失路径） |
| 25 | 按键绑定，第二阶段：就地编辑已有行的组合键（改键）、带参数的动作（打开 app / 文件夹 / URL / 设置面板）、桌面切换、窗口恢复、按下/释放两阶段的切换器动作，以及给动作选择器分组（自绘弹窗没有分隔项） | 按键绑定功能，设计轮 1–3 + 实现审查轮 1–3，2026-10-12 | —（范围） | 用户把第一阶段冻结在无参数动作并延后改键；删除默认行再新增一行已能达成同样结果，且「恢复默认」可撤销。桌面切换需要一个能用的机制（合成 Dock 滑动是在 macOS 26 上不移动 Space 的探针），恢复需要今天没有任何东西持久化的按窗口预吸附状态 | 下次改动 `src/key_bindings/` 时，或用户要求第二阶段时 |
| 26 | 没有 A2 场景端到端驱动「用户绑定：录制 → 确认 → 执行」这条路径（切换器与剪贴板热键各有自己的场景，但在设置 UI 中录制的绑定没有） | 按键绑定实现，审查轮 3，2026-10-12 | MEDIUM（覆盖缺口） | 这类场景必须通过系统事件流注入全局组合键，因此每次运行都会抢焦点，需要用户同意；录制器的决策改由 A1 断言（`release_wait_step` 的完整序列、`draft_rejection`、队列的触发再授权、迁移与回退矩阵），`scripts/e2e/settings-layout.sh` 则断言该页几何、侧边栏条目与已发布状态不变量，并为缺少这些字段的快照准备了反例。GUI 中明确未验证的：取消录制会恢复新增行、草稿会因窗口关闭或权限撤销而被清除、离开页面会取消——每项背后的状态在 A1 有断言（`has_draft`/`pending_binding_recording`、无条件的主线程清理），但没有场景驱动该交互 | 下次改动录制器或新增行时，或首次报告录制的绑定不触发、新增行卡住、或草稿陈旧时 |
| 27 | 自 Key Bindings 页合并成一个扁平列表后 `scripts/e2e/settings-layout.sh` 未再运行，因此其几何断言（一张卡片覆盖其行、卡片底部跟随实时行高）与迁移后状态不变量（混合旧配置下 `key_bindings_live: 5, key_bindings_entries: 13, key_bindings_enabled: true`）只被部分验证 | 按键绑定实现，审查轮 12，2026-10-12 | MEDIUM（覆盖缺口） | 该场景驱动真实窗口并抢焦点，每次运行都需要用户同意。*已*验证的：`binding_state_problem` 的反例可单独通过（含修正后的混合分组迁移现在产生的 `live=5 / entries=13 / enabled=true` 快照，在用户真实配置上核对——`[key_bindings] published 5 live binding(s) from 13 entr(ies)`，修复前是 13），卡片覆盖的调试断言由 `scripts/dev-restart.sh` 下全部七个设置页加 1/18/0 绑定变体跑到，零覆盖或 panic 行，`live_row_height` 回归由 A1 测试钉住 | 下次改动 Key Bindings 页布局或 `page_canvas.rs` 时，或下次带焦点同意运行 A2 时 |
| 28 | `SettingsButtonRole::Compact` 的 normal 与 hover 两个 token 在 `card_bg` 上只差 1.024:1，而且该角色**已没有设置页调用点**来支撑现在就修 | 行按钮 hover 修复，2026-10-14 | LOW（token 设计） | 本条最初声称鼠标页的「Add mapping」条带位于 `field_bg` 面板上、因此仍需要 `Compact`；**那是错的**——该条带被加到 `card_bg` 上（`page_builder.rs:1293`），所以它带着同样的 1.024:1 hover，并在同一次改动里被修（按键绑定的「Add binding」条带也一样）。现在每个设置按钮都指名一个有可见 hover 的角色，`every_role_the_settings_pages_ask_for_has_a_visible_hover_on_the_card` 会在任何页面再次伸手要 `Compact` 时失败。剩下的只是*角色定义*本身：重定义其 hover，或把「字段族按钮」与「内嵌字段」拆开，会一次移动多个界面，而目前没有任何东西需要它 | 下次改动 `SettingsButtonRole` 的调色板映射时，或 `Compact` 出现第一个新调用方时（源码门禁会点名它） |
| 29 | 鼠标页的映射行与「Add mapping」条带是凭着 Key Bindings 模型图加样式文档移到 `SettingsButtonRole::ROW_ACTION` 的；`docs/pictures/mouse.png` 早于 token 层，它把这些控件画在带底色的 HTML 表格条带上而不是 `card_bg`，所以鼠标页的确切预期表面从未对照更新过的参考核对过 | 行按钮 hover 修复，2026-10-14 | LOW（未核对的表面） | 该角色满足规范规则（`button_bg` + 边框 = 文档 §6 的次要动作表面），且 hover 在两种模式下现在都可感知；只有*模型图*一致性未核对，而没有更新过的鼠标页参考可对照。Key Bindings 页已在运行中的 app 上目视确认（`--open-settings=key-bindings`）。相关：Key Bindings 模型图把整宽的「Add binding」条带画成 `field_bg` 族底色，而文档的三角色按钮模型（§6）没有这种东西——该改动遵循了文档，所以模型图与代码在此处分歧 | 存在更新过的鼠标页（或 Key Bindings）参考时，或下次改动任一页的行渲染时 |
| 31 | 极端配置 `appearance.corner_radius` 会把切换器页脚标题挤到不可读宽度：`theme::footer_text_frame` 的 `.max(1.0)` 只保证 1pt 的 frame，于是预留区（角内缩 + 28pt 按钮 + 间隙，对称施加）可以吃掉整个面板 | 切换器/HUD 设置按钮实现审查，R1（finding 7） | MEDIUM（用户可见行为，尚无约定的回退） | 按钮本身仍在角内，且默认 32pt 半径有很大余量（在 560pt 面板上预留区大约到 r ≈ 232 才开始咬人），所以这是刻意构造的边界，不是回归。修法是一个用户尚未做出的*选择*：抬高页脚条带（有界的 F1 渐变，因控件居中而确实减小所需内缩）、给文本设一个写入文档的下限，或在这样的半径下隐藏该条目。在没有该决定的情况下实现其一，等于对一处可见行为改动进行猜测 | 用户选定回退方案时，或首次报告页脚标题变得不可读时 |
| 30 | 无法确认 Fast 模式确实被*使用*：一轮会记录它请求的 tier 和 codex 报告的拒绝，但不记录服务器实际处理的 tier | 审查设置（模型 + Fast），实现，2026-10-14 | LOW（验证边界） | 不引入新机制时唯一的证据是 codex 自己的 OTEL 行（`RUST_LOG=codex_otel.log_only=info` → `event.kind=response.completed … service_tier="priority"`），那意味着 helper 为 CLI 设置 RUST_LOG 并解析其 stderr——一套自己的诊断协议，正是 AGENTS.md 警告的「为满足某一轮而存在的仪器」形状。没有任何东西声称该 tier 被用上：公告与归档的 `service_tier` 说的是*请求*，而 `service_tier_rejected=yes` 加一条 stderr 备注标记拒绝。2026-10-14 在 codex-cli 0.162.1 上实测：`fast = true` 时服务器回显 `service_tier="priority"`，`fast = false`（`service_tier=default`）时不会 | 首次某一轮 `fast = true` 被报告为实际上并不更快时，或首次怀疑静默降级时 |
| 32 | 拖动滑块时，每一次连续 action 都会提交 `keystroke_display.max_extent_percent`；400ms 的落盘防抖是静默期，不是松手提交 | keystroke 最大尺寸审查，R1–R2（finding 2） | HIGH | 写入的值与松手提交会写的相同，且配置合并是逐字段的，所以可观察结果只是拖动期间多写几次、而非错值；改成松手只提交一次需要第 33 条那个可靠的手势结束信号，在这里修只是把同一个竞态挪个位置 | 下次改动 `settings/dispatch.rs` 的滑块 action 路径时，或跟踪结束信号落地时 |
| 33 | `sendEvent:` 不是可靠的滑块跟踪结束点：NSSliderCell 的跟踪循环可能在正常分发之前就消费掉 mouse-up，因此在窗口分发点结束尺寸预览是尽力而为，漏掉一次就回退到 3 秒 watchdog | keystroke 最大尺寸审查，R1–R2（finding 4） | MEDIUM | 一次短拖动最多能让预览（虚拟键帽、真实输入被丢弃）存活 3 秒；正确的结束点在原生跟踪边界内，意味着自己跑跟踪或钩住 cell——设置事件路径上的新仪器。修复期间实测：来自 action 处理器的事后修正、`mouseUp:` 覆写和一个延时定时器都会被 cell 撤销，这正是吸附改用 `allowsTickMarkValuesOnly` 的原因 | 下次改动滑块跟踪或预览生命周期时，或首次报告预览卡住时 |
| 34 | 100% 时流向上限是按完整 `screen.frame` 计算的，而 `clamp_origin_to_visible` 只移动原点，因此一个高或宽超过可见区域的面板不会被缩小以适配 | keystroke 最大尺寸审查，R1–R2（finding 5） | MEDIUM | 50% 默认值留有很大余量，而上限只是*允许*用户要求的尺寸；把最终尺寸夹到可见 frame 是一个可见行为决定（它也会改变靠近边缘的已保存位置的含义），并且需要渲染器与状态机共用同一个有效预算 | 下次改动面板摆放或预算时，或在大上限下面板被报告出现在菜单栏或 Dock 之下时 |
| 69 | `scripts/e2e/panel-edge.sh` 的描边检查失败：`check 1 outline (white backdrop)` 实测边缘对比 4.6 tone units，低于仪器 8-tone 的判定下限（其中 `panel-edge: check 1/top` 还报「outline off 时边缘与内部仍差 0.3，噪声下限 2」） | 设置页间距与剪贴板修复任务的完整门禁（`--full` 全授权），2026-11-02 | MEDIUM（既有失败，非本次改动引入） | 已对照确认与本任务无关：把 `src/clipboard/` 全部改动 stash 回 HEAD 后同一检查以相同数值失败。本任务改动的是标题间距与拖拽命中，不涉及面板描边。未在本任务内修，是因为描边对比度涉及材质合成与测量阈值，需要独立判断是仪器余量还是真实视觉退化 | 下次改动面板描边/阴影/材质合成或 `panel-edge.sh` 的测量阈值时；或首次报告「面板边缘看不见」时 |
| 71 | `scripts/e2e/scrollbar-style-flip.sh` 失败：`FAIL the system really switched the settings page to space-taking legacy scrollers: style=1 footprint=0`（13/14 checks） | 同上，2026-11-02 | LOW（环境相关，非本次改动引入） | 该场景要求系统在 legacy 与 overlay 滚动条之间真实切换；本机切换后 `footprint=0`，即系统未真正采用占据空间的旧式滚动条。这是系统偏好层面的事实，与代码改动无关，也无法在测试内伪造。其余 13 项检查通过 | 换一台会在切换后真正改变 footprint 的机器/系统版本再跑时；或该场景改为在切换后读一个不依赖 footprint 的信号时 |
| 72 | `scripts/e2e/tab-repeat.sh` 失败：`AssertionError: timed out waiting for the first repeat to step and the rest to be throttled`（状态停在 `event=selection`，switcher 面板可见） | 同上，2026-11-02 | MEDIUM（既有失败，非本次改动引入） | 该场景测的是长按 Cmd+Tab 时首次重复步进、后续节流的时序，依赖系统按键重复速率与事件注入时机；本任务未触碰按键重复逻辑。未在本任务内修，因为需要单独判断是注入时序不稳还是节流实现问题 | 下次改动按键重复/节流逻辑或切换面板的重复处理时；或该场景在本机稳定可复现时 |
| 73 | 完整门禁的 3 项环境性 NOT RUN：`panel-contrast.sh`、`space-desktops.sh`、`space-groups.sh` | 同上，2026-11-02 | LOW（未运行覆盖，环境限制） | 需要多显示器、另一个桌面、或绑定的 Space 快捷键等本机不具备的前置条件；场景自己报告 NOT RUN 而不是通过，这是设计如此 | 在有对应硬件/桌面环境的机器上跑 `--full` 时 |
| 74 | 本任务的完整门禁期间，`panel-action-keys.sh` 一次因环境前置条件失败：`TextEdit is already running; quit it first (this scenario hides the whole app to test Cmd+H)` | 同上，2026-11-02 | LOW（环境前置条件，非缺陷） | 该场景要测 Cmd+H 隐藏整个应用，要求 TextEdit 未运行；当时机器上 TextEdit 已在运行。退出 TextEdit 后重跑 **PASS**。记在这里不是因为它需要修，而是提醒下一个人：M2 全量运行前先退掉 TextEdit，否则这条会红 | 无（已经确认是前置条件）；若将来该场景无法自愈地处理这个前置条件时 |
| 75 | `scripts/e2e/tab-repeat.sh` 的两处覆盖边界未被证据覆盖：(1) **早发布顺序**（主线程在 step 与后续节流之间发布一帧）没有构造出使断言失败的产品状态，因此"读阶段最终提交帧"这一设计对它的独立性只是结构性论证，不是实测；(2) 原来那个竞态的帧序列**没有保留为离线回归用例**——该场景是独立的 M2 脚本，没有 selftest 骨架，要保留就得新建一个带桩状态流的测试装置 | tab-repeat 竞态修复（`tab-repeat-flake`），代码审查 round 2，2026-11-02 | LOW（未运行的反例 + 未建立的离线回归） | 已运行并报告的有效负例有两个：禁用节流（`repeat_step_due` 恒真）得到 `stepped=4, throttled=0`，两条计数断言都失败；主线程丢弃推进（临时改 `overlay/callbacks.rs` 的 `horizontal_nav_index` 赋值）得到 `expected_index=2 committed.index=1`，身份断言失败。两者都证明当前断言的判别力，但都不构成"早发布顺序已覆盖"。新建带桩状态流的自检属于新的测试装置，超出本次修复范围，审查也同意本次不扩展。 | 下次改动该场景的采样、等待或阶段划分时；或有人再次报告 tab-repeat 不稳定时；或 `scripts/e2e/` 引入通用的状态流桩骨架时 |

| 36 | `scripts/e2e/panel-contrast.sh` 的 `filter-row` 取景（`ROW_Y_PT=62`）在当前面板布局下对**所有**材质都报“11049/54000 像素成带状变化，不是文字”，因此该区域无法测量；只有逐个页脚 caption 区域仍可用 | frost 浅色修复，审查轮 4，2026-10-16 | MEDIUM（门禁） | 该失败与材质无关（frost 与 liquid-glass 一致），指向取景坐标陈旧（搜索框/筛选行的 y 与选定时不同），不是被测改动造成的对比度回归；页脚区域由实际标签坐标得到、仍然可用 | 下次改动剪贴板 picker 头部/筛选行布局时，或再次依赖该场景的 filter-row 判定时——用 `--e2e-state` 的实际控件 frame 重定 `ROW_*`，并确认差分只来自字形 |

> **订正（2026-10-21，unbundled 安装交接审查）。** 审查轮 1 指出：杀掉 unbundled 实例（SIGTERM）不是成功退出，其 plist 设了 `KeepAlive.SuccessfulExit=false`，因此 launchd 会在大约 8 秒后拉起替代进程（实测 `state = spawn scheduled` → t+8s `state = running`，新 pid），而那时 dev 构建还没结束；替代进程随后占住实例锁，dev 版静默退出。当时我在 `--note` 里补了一句「已装的 `.app` 通过 SMAppService 登录项也有同样形态」，**这句是错的，在此撤回**。为判断这句而实测（与我们的代码无关，只关乎 launchd 语义）：一个临时 ad-hoc 签名的 `.app` 用真实 `SMAppService.mainApp` 注册成登录项（`status = 1`，`sfltool dumpbtm` 可见）后收到 SIGTERM，15 秒观察窗口内始终没有重启。普通 GUI app 的 job 是 `submitted by runningboardd`，出现在 `launchctl print` 但不在 `launchctl list`，随进程消失——它是瞬态的，且不带 `KeepAlive`。`SMAppService` 提供的是登录触发，不是运行期守护；只有 unbundled 的 plist 要求进程监督。因此 `dev-restart.sh` 对已装 `.app` 的既有处理本来就是对的，该 HIGH 只适用于 unbundled 路径，修复完整，`.app` 无需改动。测量用的临时 `.app` 已注销（`status` 回到 0）并删除：无进程、无 launchd job、无启用状态的登录项；`sfltool dumpbtm` 只留一条 `disabled` 的失效记录（bundle 已不在磁盘），无法启动任何东西。`/Applications/Oh-My-Tab.app` 的 BTM 记录未被触碰。


## 2026-11-02 — #70 关闭：`settings-open-latency.sh` 的 0ms 来自发布坐标错误，已修

`picker_settings_rect_top_left()`（`src/clipboard.rs`）直接返回 options orb 自己的 `frame`。玻璃材质下
`install_glass_chrome` 把每个头部控件包进它自己的壳（`NSVisualEffectView` / `NSGlassEffectView`）并只把**壳**挂到
strip 上，于是 orb 的 `frame` 是**壳内局部坐标**：实测 `panel_material = opaque` 报 `(510, 19, 34, 34)`（正确），
`panel_material = frost` 报 `(0, 0, 34, 34)`（错误，控件实际画在右侧）。场景把这个矩形乘进一次桌面点击，于是点在
面板左上角：popover 从没打开，设置点击时间也就从没发布，场景因此测出 0ms（warm 与 cold 都一样，不是偶发）。

这一项起初按「既有失败、非本任务引入」记入 #70；追查后确认它是一个**产品缺陷**——任何按这个发布矩形做自动点击的
调用者都会点到错误的位置，不只是这一个场景。

修复：从 orb 向上走到 header 真正定位的那个视图（strip 的直接子视图，有壳时就是壳）并返回**它的** frame；遇到 strip
或已脱离的视图即停止，不会爬出头部去报窗口的 frame。

回归断言：`assert_header_controls_are_live`（`src/clipboard/smoke.rs`）断言**发布出来的**矩形等于
`picker_header_frames()` 的 `options` 位置，而不是断言「读的是哪个视图」——只改读取方式而没改对数字的修法同样会红。
反例已验证：撤掉向上遍历后 frost 与 liquid-glass 都失败，opaque 仍通过（无壳）；恢复后三种材质全过。

A2 实跑：`scripts/e2e/settings-open-latency.sh` PASS——`warm click 112ms <= 400ms (delivery 1ms, window 100ms),
cold click 509ms > warm`，测量恢复有效，且 warm 明显快于 cold。

**顺带纠正一处我自己的误判**：我一度以为场景里的 `* scale` 是 bug（乘出来比屏宽还大）。不是——cua 的 desktop target
收的是**桌面像素**并自行换算（返回里写着 `Sent screen-absolute click at desktop-pixel (1884,642) -> screen-point
(942,321)`），场景是对的。
## 已在同一会话内关闭（不要重新打开）

下列各轮都在预算政策存在之前就已在本会话内修完；记在这里只是为了后来的读者不必重新推导。修复都在树里，并带有各自的 A1 反例。

- 条目 20（`shipped_release_notes_satisfy_the_renderer` 门禁）：**该检查已于 2026-10-12 按用户指示移除**，此前已把选择摆给用户（从历史 note 中剥离行内 markdown，或把扫描收窄到已发布的版本）。`release_doc_dev/0.2.2.md`（en）与 `0.2.3.md`（三个 locale）仍带 `**`，`render_release_notes_markdown` 会在 About 页的 notes 中原样显示它们；已经没有东西再断言这一点，所以一条引入行内 markdown、或丢掉一个 locale 块的 note 只能靠审查发现。`cargo test` 重新变绿（855 passed / 0 failed）。
- R12–R18：阶段性资格证据的所有权（每遍 staging、`FORGET_EPOCH`、prewarm 路径）。
- R21–R22：卡片渲染决策（`thumbnail_rendered`）、精确焦点检查的顺序，以及 `scripts/e2e/space-desktops.sh` 中正常路径的分支断言。
- R24–R28：跨桌面收录的 AX 身份历史（按线程证据 staging、计数的 pass epoch、生命周期否决、标记回收）。
- 原点 Space 的前台进程（曾是这里条目 5）：**在本机上不是缺陷。** 2026-10-07 实测：一次跨 Space 提交后经 `SLSManagedDisplaySetCurrentSpace` 返回，原点 Space 显示的是切换前最前台的那个 app，随后用户跑了真实场景——用切换器切走、用四指横向滑动返回——前台 app 是正确的。参考实现用 `SLSSpaceSetFrontPSN` 修这个问题，是因为它通过 `_SLPSSetFrontProcessWithOptions` 把 app 提到前台；我们的激活路径不会破坏它，而 SLPS *rescue* 路径（共用那个调用）在两次测试中都没被走到，因为激活自己完成了切换。如果哪天出现「返回某个桌面后前台 app 不对」的报告，修法是备好的：在前台切换前快照 `NSWorkspace.frontmostApplication` 与原点 Space id，切换后再调用 `SLSSpaceSetFrontPSN`，且仅在目标的跨 Space 归属已确认、原点前台不是我们时调用（这个保护避免撤销 raise，AltTab #5586）。
- `scripts/e2e/settings-layout.sh`（曾是这里条目 7）：长期 33/44 的失败是一个陈旧常量（`TOP_PADDING = 50` vs 规范的 48）加上同一 token 迁移留下的另外三处期望（行内按钮高 28 -> 32、行距 62 -> 60 = 52 + 8、卡片到头部 77 -> 72.2 = 24 + 4 + 20 + 16.2 + 8）。看起来不在网格上的 58.7 步距，是通过某一行的值标签量到的同一行距，该标签比其行标签高 1.3pt。已修到 44/44，未放宽任何容差。

- 终端分类目前还读不到系统最前台 app。`NSWorkspace.frontmostApplication` 属于主线程，而 `terminal_evidence` 跑在 `ax-raiser` 上，所以该读取被去掉，`frontmost_pid_matches` 为 `None`：当 raise 实验带 `--activation-api` 时，终端因此是 `unknown` 而不是 `landed`，产品路径则完全不记录 terminal（`terminal=-`，2026-10-08 实测，`scripts/e2e/space-desktops.sh --include-focus` 仍 PASS）。延后是因为诚实的修法是主线程验证通道，而第二阶段修复步骤无论如何都得建它；为诊断让一个后台 AppKit 调用活着，正是该不变量禁止的越界。触发：加入该通道的改动（届时在主线程采样最前台 pid 并作为纯数据带回），或 terminal 被移入产品行为的任何改动。

- 单独 `setEnabled:` 会让一个**填充了 layer 的 `SettingsButton` 看起来仍是激活的**：该样式按钮自己画 layer 填充，`setEnabled:` 不会让它变暗，所以禁用的主按钮保持全量 accent、读起来像可点（命中测试仍正确；只有外观在说谎）。在构建 Key Bindings 新增面板的 OK 按钮时发现，该按钮现在在本地用 `apply_panel_button_dim` 把自己降到半透明，符合样式文档的禁用规则（控件填充 50% 不透明度）。延后是因为诚实的修法属于 `SettingsRow::set_view_enabled_with_tooltip`——为样式按钮加一个分支——而那会改变 app 里每一个禁用按钮的外观，是一次独立的视觉审查，不该夹带进这次改动。触发：下次改动 `set_view_enabled_with_tooltip` 或 `SettingsButtonRole` 时、对禁用控件做一次视觉巡检时，或首次（截图）报告某个禁用按钮看起来可点时。

- **样式按钮的禁用外观**只被局部修复。`setEnabled:` 不会让填充了 layer 的 `SettingsButton` 变暗，所以禁用按钮保持全量填充、读起来像可点（命中测试正确；只有外观在说谎）。Key Bindings 新增面板把它自己的两个按钮降到半透明（`apply_panel_button_dim`，样式文档 §10 规则），但 app 里其它每个禁用的样式按钮仍显示其正常填充。通用修法属于 `SettingsRow::set_view_enabled_with_tooltip`（为样式按钮加一个分支），并会改变每个禁用按钮的外观，那是一次独立的视觉巡检，不该折进一次布局改动。触发：下次改动 `set_view_enabled_with_tooltip` 或 `SettingsButtonRole`、对禁用控件做一次视觉审查，或（截图）报告某个禁用按钮看起来可点时。

- 跨桌面 raise 的恢复覆盖证据（审查第 2 轮以 MEDIUM 提出：删掉动作前等待也缩短了恢复覆盖）。仍有三种状态缺少反例：第一次 AX raise 没匹配到任何元素、目标只是迟到、以及跨桌面*最小化*恢复。延后是因为每种都需要专门搭的场景——首次尝试时元素缺失、延迟到达、停在另一桌面的最小化窗口——而今天没有东西能从外部强制这些状态。*已*覆盖的：`scripts/e2e/space-desktops.sh --include-focus` 端到端驱动 rescue 分支，并现在**同时**核对系统最前台 pid 与精确的聚焦窗口（第 4 阶段），而 `--other-desktop-no-activation` 让被抑制的激活分支变得确定（2026-10-08 实测：`activation=false`、`first_rescue_ms=0`、`elapsed_ms=216`、目标 app 最前台、聚焦窗口 == 所选那个）。触发：下次改动 raise 或恢复路径时，或首次报告一次迟到或最小化的跨桌面切换没有落地时。

- 通知**点击**路径没有断言。`did_receive_notification_response`（`didReceiveNotificationResponse:withCompletionHandler:` 委托方法）只有在用户点击更新或剪贴板通知时才被走到，且无法由 smoke runner 驱动：回调会读 `response.notification.request.identifier`，而 `UNNotificationResponse` 没有公开构造器能造一个假的。它的参数个数是正确的——三个显式参数，不同于 2026-10-08 崩溃的 `willPresent` 回调，后者少一个参数，因而把通知对象当成了 completion handler——而且它的零参数 completion block 用的正是该模块授权 block 已经成功运行的同一套手写 invoke。作为未运行覆盖延后。触发：点击路径的任何改动，或报告点击通知没有反应时。

- keychain 弹窗**已解决且机制已被测量**（2026-10-08）：ACL 是按*创建*该项的 app 判定的，所以 ad-hoc 构建创建的项会让之后每个构建都成为陌生人（对它 `SecItemDelete` 会被 `errSecInvalidOwnerEdit` 拒绝），而 Developer ID 签名构建创建的项能在重建中存活（探针与真实 app：67 ms，无弹窗）。dev bundle 现在用 Developer ID 签名，那次一次性重置——用户删除该项，app 新建一个并把旧存储留作 `*.failed-<ts>`——已在本机执行。这里没有待办的 backlog 工作；仍未验证的是早于 Developer ID 签名的*发布版*安装，它需要同样的一次性重置（发布渠道今天确实用 Developer ID 签名）。

- **整行选择浮层必须留在该行控件之下**（2026-10-13）。把绑定行移到共享 builder 上后，浮层跑到了上面（`addSubview:` 追加，末尾即顶部），于是透明浮层吞掉了 switch 的点击，点 switch 反而选中了行。修法是用 `addSubview:positioned:relativeTo:` 放到 -1 索引，并由 `debug_validate_row_overlay_is_below_controls`（A1，经 `--smoke-settings-layout`）断言该顺序；把普通 `addSubview:` 恢复回去即可证伪（报告浮层索引 5 vs switch 4）。给下一位读者的提示：先试过基于 `hitTest:` 的检查，它在 smoke runner 中**不可**用——它返回哪个视图取决于窗口坐标状态。子视图顺序才是确定性事实。

- **按键绑定页脚的 segment 门控只有一条 A1 断言，没有 A2**（2026-10-13）。`--smoke-settings-layout` 驱动 `update_binding_controls_enabled` 并对照页面状态断言两个 segment 标志（证伪：去掉 `-` 的选择门控会让它报告 `remove=true (want false)`）。*未*断言的是端到端路线：一个选中某行、点 `-` 单元格并观察 `entries` 下降的 A2 场景。本轮已手工验证（`selected row 1` -> `removing selected row 1` -> `2 entr(ies)`），以及 `+` -> `binding add panel opened`，但 tier-B 证据不是断言。作为未运行覆盖延后。触发：下次改动页脚控件时，或 `scripts/e2e/settings-layout.sh` 增加按键绑定章节时。

- **分段控件上的 `NSControl::setEnabled:` 值得一条注释，而不是一条规则**（2026-10-13）。合并后的页脚控件第一版把整控件的 `setEnabled:` 排在逐 segment 调用之后，理论是 `NSControl` 的 setter 会重置每个 segment。对照真实控件实测（通过 `--smoke-settings-layout` 把两种顺序都证伪）：它**不会**——两种顺序产生相同的逐 segment 标志，所以原来的顺序从来不是 bug。注释现在记录的是实测而非理论。无需进一步工作；记录于此以免仅凭 AppKit 头文件又把错误理论「修」一遍。

- **self-frontmost 标志的通知投递未运行**（2026-10-13）。窗口动作的组合键现在会在本 app 最前台时放行，于是设置里的文本框能保留 Option+方向键的编辑键。规则有断言（单元测试，去掉 pass-through 分支即可证伪），该标志的*接线*在 `--smoke-settings-layout` 中断言（`debug_validate_self_frontmost_wiring`：控制器回应两个激活选择器且标志能往返）。目前没有任何 tier 覆盖通知本身：smoke 运行从不把本进程变成活跃应用，所以 `NSApplicationDidBecomeActiveNotification` / `DidResignActiveNotification` 从不投递，该标志全程合法地为 `false`（实测：`show_settings()` 加一段泵过的 run loop 之后 `nsapp_active=false`）。在那里断言一个值，即使把发布逻辑删掉也会通过。触发：下次改动该标志时，或出现一个激活设置窗口并在文本框中按 Option+方向键的 A2 场景时。

- **待定手势会被任何真实按键清除**（2026-10-13）。`decide_key` 现在拥有清除逻辑，所以接线在被测函数内部（第一次尝试手工断言该规则，把调用从 tap 路径移除后仍然通过——移进去之后被证伪）。只覆盖了纯规则及其位置；真实键盘序列（Command 点按、Command+C、350ms 内再按 Command）没有覆盖，因为它需要活的 tap。触发：下次改动手势处理时。

- **侧边栏墨迹测量的「渲染并扫描」那一半没有单元测试**（2026-10-14，侧边栏对齐审查 R4，LOW——覆盖缺口）。`pixel_rows_to_parent_span`（像素行 → 父空间的换算，含翻转分支与半像素）是参照独立期望断言的，其反例在本任务所替换的实现上会失败。仍未被单元测试覆盖的，是渲染该按钮并判定哪些像素是墨迹的那一半：那需要真实 AppKit 会话，所以只由 `--smoke-settings-layout` 在三个 locale 下走到。审查员指出该扫描仍包含决策逻辑，而不只是纯 I/O。触发：下次改动侧边栏渲染或 `child_ink_span_in_parent` 时，或下次某次 smoke 运行报告某行明显画了字却量不到墨迹时。

- **显示器 backing 变化不会重新解析侧边栏标签几何**（2026-10-14，侧边栏对齐审查 R7，MEDIUM——按用户决定延后）。`center_sidebar_label` 按解析出的 frame 做缓存，键为行高、标签宽度、标题、字号与 backing scale，所以屏幕变化后重新查询会正确解析，纯颜色调用方则复用缓存。缺的是*触发*：没有东西观察 `NSWindowDidChangeBackingProperties`，所以窗口被移到不同 scale 的显示器后，会一直沿用旧显示器上解析出的 frame，直到某个其它动作重跑定位（切页会）。测量只在一个 2x 显示器上做过，所以跨显示器的误差大小未验证；同一标签在 1x 与 2x 下渲染最多差 0.25pt（四个标题中三个为 0.0000pt），低于 1pt 的断言容差，也低于一个显示器像素。触发：报告在显示器之间移动设置窗口后侧边栏文本错位，或下次改动 `center_sidebar_label`、设置窗口的观察者、或 `rebuild_settings_content` 时。

- **成功 toast 没有对照它实际显示的字符串做断言**（2026-10-14，设置导入/导出审查 R3，LOW——覆盖缺口，延后）。`bubble_metrics` 对 `BubbleKind::Success` 的形状有单元测试，且那两条设置 toast（「Settings exported.」/「Settings imported.」）在三个 locale 下都远短于 220pt 的单行预算，但没有任何东西在活的 cell 上测量这些具体字符串——将来更长的翻译或气泡宽度改动会静默截断。部分导入的说明刻意避开这条路径（它用 NSAlert 正因为它放不下）。触发：下次改动成功 toast 文案、tooltip 字体、或 `bubble_metrics` 时。

- **`--tasks` 不显示 session 属于哪个后端**（2026-10-16，pi reviewer 集成，真实 pi 审查 R1，LOW——可见性增强，按仓库预算延后）。新增的 `session-backend` 文件记录了每个任务的 session 由 codex 还是 pi 签发，切换 reviewer 时旧 session 会被丢弃并在 `session-log.tsv` 记 `discarded`；但 `--tasks` 的 `state` 列只看 `session-log.tsv` 的最后一个事件，不读 `session-backend`，所以列表无法直接回答「这个任务现在挂在哪个后端上」，也不能解释那次丢弃。不影响 `--tasks` 已有的承诺（session / 健康 / 在会话内轮数），只是少了一个跨后端排查用的列。触发：下次改动 `--tasks` 的列或 `task_row` 时，或出现「切换 reviewer 后无法判断哪个 session 还活着」的实际困惑时。

- **`handle_hover_at` 不比卡片视口裁剪命中区**（2026-10-16，图标选中样式审查 R1，MEDIUM——本次未在真机验证，延后）。它只逐张卡片比 frame：滚动时最后一排的 frame 本来就伸到视口下方（scroll teaser 的由来），所以指针停在底部标题栏上时，坐标换算到文档坐标后有可能落进那张卡，于是「点在状态栏上却选中了上面一行」。本条来自代码结构推断，未在真机复现。触发：下次改动 hover/tracking 路径时，或首次报告滚动时选中卡住、乱跳时。

- **`smoke_selection_ring` 的名字与 doc 仍以「环」为中心**（2026-10-16，图标选中样式审查 R1，LOW——命名与文案，延后）。它现在同时断言色板形状、关闭按钮的 scrim 数量与隐藏状态、以及按钮实际携带的字形墨色（`glyph_ok`），而名字和 doc 只提「环」。触发：下次改动该 runner 时。

- **新色板的深色模式与 Reduce Transparency 只在渲染稿上看过**（2026-10-16，图标选中样式审查 R1，LOW——未运行覆盖，延后）。浅色模式有真机截图；深色只有按代码数值渲染的模拟图，Reduce Transparency 完全没看过（Reduce Motion 无关：这次没有加动画）。触发：下次改动色板绘制时，或首次报告深色/降低透明度下选中态看不清时。
- **一次未复现的测试失败**（2026-10-16，图标选中样式 + 缩略图色板改动，MEDIUM——门禁不稳，延后）。删掉一个测试后的那次 `cargo test --lib` 报 `1087 passed; 1 failed`，但失败名未被捕获（抓取用的 grep 模式写错了），此后连续 18 次全绿。最可能的原因：`theme` 的几何测试要跨多次调用读全局 `CONFIG`（`card_h()`、`card_title_font_size()` 各读一次），而同一测试二进制里 `overlay/cards.rs`、`clipboard/{persist,detail,text_style}.rs`、`onboarding.rs` 的测试模块会**写** `CONFIG`，并行执行时两次读之间可能被改。触发：它再失败时先抓名字（`cargo test --lib 2>&1 | grep -A8 '^failures:'`），或下次改动这些几何测试时——最省的修法是让几何函数只读一次配置（把两个行高作参数传入，测试改成纯函数调用）。

- **窗口恢复提交判定的「调用点接线」没有自动化覆盖**（2026-10-17，隐藏菜单栏图标 + 窗口动作审查 R5，LOW——覆盖缺口，延后）。`arrange_landed` 本身有单元测试（把规则改成恒 false 会失败），但**调用点**是否使用它的返回值没有任何测试覆盖：把 `apply_direct` 改回忽略 `finish_snap` 的返回结果，现有测试仍会通过。真正覆盖需要驱动 AX 写回（`--smoke-*` 里没有可写窗口的稳定夹具），属于"测试仪器完善"而非用户可见缺陷，按仓库规则延后。触发：出现可按脚本写入 frame 的 A1 夹具时，或下次改动 `apply_direct`/`apply_direction`/`apply_display_move` 的提交路径时。
- **磨砂地板还差两条验证**（2026-10-17，frost 亮度地板审查 R1，LOW——未运行覆盖 + 仪器，延后）。(1) `scripts/e2e/panel-contrast.sh` 还没对 `FROST_FLOOR_ALPHA = 0.4` 跑过：代码注释里的 0.805→0.880 是临时 python 采样（与 backlog 里图标那条同一缺口），触发：下次改动该常量或材质路径时跑一次并留记录。(2) 白纱的**视图树**回归目前只有纯谓词测试（`carries_over`，钉住「三种装饰都不随材质迁移」），没有真的在应用里做一次材质往返/主题切换的断言；触发：下次改动 `swap_backdrop` 或 `apply_live_properties` 时，或在 keystroke/clipboard 的材质 smoke 里补一条「frost 恰好一层白纱、其他材质零层」。
| 41 | AppKit 调用层硬化（`ClassBuilder` 迁移）后，仍有 **252 处**手写 `class_addMethod` + 手写类型编码：`lib.rs` 126、`clipboard/notifications.rs` 38、`updater.rs` 31、`settings/select.rs` 16、`clipboard/detail.rs` 16、`clipboard/text_style.rs` 5 等 | AppKit 调用层硬化，代码审查 R1–R3 | MEDIUM（错误面） | 这些类的回调分散在多个模块（`OhMyTabClipboardWindow`/`OhMyTabClipSearchField` 的回调在 `notifications.rs`，方法签名一改就跨文件）、或方法数过多（`lib.rs` 的 controller 与菜单目标各 700+ 行）；已在 `ffi::dynamic_class_tests` 里用**逐个具名 getter** 的门禁锁住已迁移的 18 个入口，未迁移部分分批跟进 | 下次改动上述任一模块的类注册时；新类一律走 `crate::ffi::build_class` |
| 42 | release 构建不执行 Objective-C override 的类型编码校验（objc2 的检查在 `#[cfg(debug_assertions)]` 内），错编码在 release 静默通过 | AppKit 调用层硬化，代码审查 R1 | MEDIUM（错误面，已知边界） | 这是 objc2 的设计；本仓库用 `dev-opt` profile（保留 `debug-assertions`）与 debug 版 `dev-restart.sh` 作为开发期缓冲。已用 `a_void_pointer_object_parameter_is_rejected_only_where_objc2_checks_encodings` 把这个事实固化成断言，而不是假装 release 也设防 | 需要 release 级 ABI 保证时：只能真正启用 release 的编码校验（改 objc2 feature 或自建注册期检查）；`cargo test --release --lib` 只证明 release 行为没坏，它不启用 override 编码检查，本任务新增的测试也明确期望 release 接受错配 |
| 43 | `StaticClass::register_once` 的 `_name` 参数未被使用（仅为调用点可读性保留） | AppKit 调用层硬化，代码审查 R2 | LOW（整洁） | 保留它是为了让调用点写明类名，与 `build_class` 的第一个参数呼应；删除后调用点会变成只有闭包，可读性下降。不影响行为 | 下次整理 `ffi.rs` 的注册助手时 |
| 44 | `clipboard/detail.rs` 新增了本地 `raw_class` 助手，与 `ffi.rs` 的 `build_class` 职责重叠（前者走手写 `class_addMethod`，后者走 `ClassBuilder`） | AppKit 调用层硬化，代码审查 R2 | LOW（重复实现） | `detail.rs` 里三个类的回调在 `notifications.rs`、签名仍是 `*mut c_void`，迁到 `build_class` 必须同时改那个文件的签名；当时它与另一个并行子代理的文件冲突，因此先用本地助手做到幂等注册 + 冲突 panic，留住迁移路径 | 下次改动 `clipboard/detail.rs` 或 `notifications.rs` 的类注册时，把三个类迁到 `build_class` 并删除 `raw_class` |
| 45 | `super` 派发「`defined` 传错类」这一失败模式**没有机器可检的断言**：`for_defined_class` 接受任何非 null 类，把定义类错写成其父类时，真实调用仍是同一条实现（`setEnabled:` 无论从哪一级开始都解析到 NSButton），因此行为断言区分不出来 | AppKit 调用层硬化，代码审查 R2–R3，GUI 验证轮实测 | MEDIUM（覆盖缺口） | 实测结论：在 `settings_select_set_enabled` 里把 `settings_select_class()` 换成 `class!(NSButton)` 后，新增的 `settings_select_super_dispatch_reaches_nsbutton` 仍然通过——那条断言只覆盖「dispatch 不递归/不崩溃/确实到达父类」，不覆盖「defined 指对了类」。后者只能靠逐点审查：这是类型系统的能力边界（`StaticClass` 无法区分「定义类」与「父类」），不是仪器缺失 | 若要机器化：注册期把每个 override 的「定义类」与 selector 一起登记成表，并在 `for_defined_class` 里校验。下次改动 `ObjcSuper` 或注册助手时评估；或首次出现 super 跳级导致的用户可见缺陷时 |
| 48 | **A2 的 settings-layout.sh 在 master 上就是红的**：15 条断言失败，集中在**跨所有设置页**的页面内边距与行距约定（`content sits under the page header padding: gap=24.0`、`content ends on the bottom padding: bottom=20.0`，以及 `unexpected=[70, 36.5, 56.0, …]` 的垂直步长），而 `docs/design-style-en.md` 写的是页面顶部 48 / 底部 72 | A2 全量运行（`--include-focus`），2026-10-22；同一场景在干净 HEAD 工作树（`/private/tmp/omt-a2-base`，744f0fc）复跑，结果同为 `FAIL (26/42 checks)` | MEDIUM（门禁红；用户可见的页面留白与设计文档不一致） | 与本轮剪贴板改动无关（该改动只新增一张卡，不碰页面内边距），且**要先判定是应用没遵守设计文档还是场景的期望过期**——那是设置页间距的独立任务 | 下次改动设置页间距/页面画布时，或 A2 需要全绿才能发版时 |
| 50 | **A2 的 tab-repeat.sh 在 master 上就是红的**：`each published forward step moves exactly one card: steps=14 mismatches=[(2, 2, 5)]` | 同一次 A2 全量运行；干净 HEAD 上同样失败 | MEDIUM（门禁红；可能是节流/发布顺序的真实缺陷，也可能是采样竞态） | 与剪贴板改动无关（未触碰切换器重复节流）；需要单独定位是逻辑还是采样 | 下次改动切换器重复/节流或该场景的采样式断言时 |
| 51 | **A2 套件跨次运行不可重复**：`panel-action-keys.sh` 在 TextEdit 运行时直接失败，而 `switch-basic.sh` 会拉起 TextEdit 目标窗口却不清理，于是套件跑完一次后再跑就会在 `panel-action-keys` 失败 | A2 全量运行两次（本轮工作树 + 干净 HEAD 工作树），两次都命中同一前置条件 | LOW–MEDIUM（测试工具：A2 自称可重复） | 与剪贴板改动无关；修法要么让 `switch-basic` 结束时关掉自己拉起的 TextEdit，要么让 `panel-action-keys` 自己处理已运行的目标（并区分用户自己的 TextEdit）——需要先定所有权语义 | 下次改动 switch-basic.sh、panel-action-keys.sh 或 run-all.sh 时，或第二次全量运行 A2 时 |
| 52 | 暂停收集与排除应用列表**没有 A2 场景**：面板 orb 的暂停/恢复、菜单栏两态标题、"暂停期间复制不进入历史"的端到端断言目前只有 A1 断言与**人工实机验证**（2026-10-22 已逐条跑过：暂停期间复制 → 日志 `baseline advanced, nothing recorded`；恢复后不补录、下一次新复制正常记录；排除 Finder 后复制 → 日志 `source application is on the exclusion list`，移出后同一操作恢复记录；菜单栏标题在"暂停记录剪贴板/恢复记录剪贴板"间正确翻转），A2 层仍无脚本 | 剪贴板隐私控制实现，2026-10-22 | MEDIUM（覆盖缺口） | 编写该场景需要真实全局快捷键（option+v）与真实复制，属于新增测试面而非修缺陷 | 下次改动暂停/排除逻辑或面板顶栏时，或补齐 A2 覆盖时 |
| 53 | 「添加运行中的应用」下拉的**选择动作无法用现有自动化驱动**：NSPopUpButton 的 NSMenu 不进 AX 树，窗口内坐标点击与 AXPress 都不展开/选中该项。已验证的是：候选列表非空（13 个，日志确认）、菜单展开后 13 项名称正确、`index - 1` 的映射经代码审查；**未**验证的是真正落库那一步 | GUI 验证轮，2026-10-22 | LOW（覆盖缺口：路径正确性靠审查，不靠断言） | 需要能驱动 NSMenu 的仪器（例如 AX 暴露菜单窗口，或用 CGEvent 在菜单窗口坐标系下点击）；不值得为此扩展现有 cua 驱动 | 下次真正有人报告"添加运行中的应用不生效"时，或需要给该控件补自动化时 |
| 54 | 设置页**行分隔线**在 A1 层没有任何断言：`--smoke-settings-layout` 的 `debug_validate_settings_page` 只收集有文字/交互的视图，分割线视图根本不在 `entries` 里（实测 dump 出 `thin views: []`）；唯一的分隔线检查在 A2 的 `settings-layout.sh`，且**只覆盖 About 页**（过滤条件写死 `page_6_about`）。剪贴板页因此少了一条 hairline 也无人报警——2026-10-23 用户在截图里发现「启用剪贴板历史 / 暂停记录」之间缺线，才补上 | GUI 验证轮，2026-10-23；修复为在 `build_clipboard_page` 补 `SettingsRow::separator_above_row` | LOW（视觉细节；修复已按该页其余 10 行的同一组件写法落地） | 想要机器可检，需要先让 `collect_debug_layout` 收录薄视图（它目前按文字/交互过滤），或把 A2 的分隔线检查从 About 页推广到所有页——两者都超出「补一条线」的范围，且 A2 场景本身因 #48 处于红态 | 下次改动 `collect_debug_layout`、`separator_above_row` 或修复 #48 让 A2 恢复绿时 |
| 58 | 访达 AXChildren 恢复的来源角色过滤**没有反例断言**：`raiser.rs` 的 children 遍历先用 `AXRole == AXWindow` 过滤再进入候选，合并测试（`candidate_window_elements_*`）拿的是预先构造好的 children 列表，因此只证明合并正确，不证明前置角色过滤：一个 role 不是 AXWindow、且没有 subrole 的子元素是否真被挡在候选之外，没有任何测试覆盖 | 访达多窗口丢失修复（`finder-ax-windows`），round 2，2026-10-25 | LOW（测试仪器rigour） | 该代码库没有构造假 AX 子元素的接缝：`AXUIElementRef` 只能由真实进程的 AX 树产生，内联桩需要把 role 读取抽成可注入依赖，属于测试基础设施改造而非本修复的范围；过滤本身只有 4 行且在角色读取处 | 下次改动 `get_ax_windows_for_pid_with_identity` 的 children 段，或该库引入 AX 测试接缝（可注入的 role/属性读取）时 |
| 59 | AXChildren 遍历的**性能只有数量级判断、没有采样报告**：跳过条件由 CG 层级 0 集合的覆盖关系决定（`ax_sources_may_be_incomplete`，纯函数并已单测），因此「健康应用不会遍历 children」是由该判定推出的结论，而不是测出来的；实际开销只在本机一次现场里落在既有的 15–60ms 采集区间 | 访达多窗口丢失修复（`finder-ax-windows`），round 2，2026-10-25 | LOW（收益未测） | 本机没有慢 AX 应用与超宽 children 列表的稳定复现条件，为此专门建采样脚手架属于 instrument 扩展；真实成本只在出现缺口时发生（一次已是批读里的一个 key，加每个直接子元素一次 role 读取） | 下次出现 AX 慢应用的采集日志，或 `[collect] ax coverage gap opened` 在正常运行中频繁出现时 |
| 47 | 切换浮窗页脚标题开关（`layout.show_footer_title`）的三项覆盖缺口：(1) 运行期接线（`ChangeFlags` → `reset_switcher`、`needs_in_place_control_sync` → 就地 `setState:`）只有纯函数层面的几何断言，没有经真实 `apply_config_change` 入口的断言；(2) A1 GUI 与 A2 场景均未运行（`--smoke-overlay`、`--smoke-settings-layout`、`--smoke-settings-state-sync`），关闭标题且窗口列表为空时的居中空态提示只有"不 panic"的纯函数保护；(3) 该开关改变面板高度，未验证"配置 reload 时正在显示的面板被收起、下一次召唤按新几何排版"这条路径 | 页脚标题开关实现审查 R1–R3（见 `.agent-review/tasks/footer-title-toggle/`） | MEDIUM（未运行覆盖 + 断言缺口） | 用户在实现阶段明确要求先不写测试、先看效果，随后才送审；三轮审查预算已用尽，本轮只补了纯函数与布局输出断言（零带子行高、reserve 阈值、卡片与浮动控件不相交、面板不超宽预算、开关→带子映射、配置兼容），这些都是 headless 可跑的；GUI runner 需要图形会话且会改动真实窗口，未在本次执行 | 下次改动该开关、`footer_band_h`、`footer_control_*_reserve` 或 `overlay::update_status_label` 时；或交付/发布前跑 A1/A2 门禁时 |



| 66 | 鼠标按键映射面板（Key Press 动作）录制到无名键时**没有任何提示**：该面板布局里没有消息行，所以只记一条 debug 日志、不写入组合键（OK 保持禁用）。按键绑定面板与剪贴板快捷键行都显示 `errors.shortcut_key_unbindable` | 键盘无名字键拒绝路径（`key-unbindable-copy`），审查轮 1，2026-10-27 | LOW（用户可见提示缺口） | 加消息行要改鼠标映射编辑面板的布局与高度（`EDIT_PANEL` 的固定 frame 里没有空行），超出「改一句文案」的范围；现状仍比改动前好：之前会把 `key#177` 存进 `EDIT_COMBO`，落盘后被配置加载器静默丢弃 | 下次改动鼠标映射编辑面板的布局/高度或录制器时；或首次报告「录制组合键按了没反应、也没有提示」时 |

| 55 | **悬停气泡的移除没有 A1 断言**：2026-10-23 按用户要求删掉设置页每行描述的悬停气泡后，那次改动附带了一条「描述标签上没有悬停出口」的检查。该检查**被验证为无效并已删除**：它按 `t(key)` 的字符串在页面树里找标签，而描述标签位于 `NSScrollView` 的 document 里——按文本查找要么找不到，要么命中页面为其他用途保留的隐藏副本（实测「6 checked」里只有 3 条是用户实际能悬停的那一类，`clipboard_enabled`/`delete_after_paste`/`paused` 只存在于窗口树）。进一步实测：窗口 `contentView` 往下的子视图递归只覆盖 1043 个视图、165 个 tracking area，**不含任何页面标签**；对滚动视图 `documentView` 递归会在主线程卡死；`isKindOfClass:` 会打到 field editor 并崩。就结论而言，代码里没有一条既能在真实视图上判定、又能跑得到那一步的路径。用户选择「删除该断言 + 记 backlog」。当前唯一的保护是 `widgets.rs::add_captioned_row` 里的 `debug_assert!(caption_tip.is_null() && title_tip.is_null())`：它只覆盖**原生** `setToolTip:`，把自定义气泡重新加回来时它不会失败（这正是 2026-10-23 之前的形态，`attach_hover` 加进去时它也是绿的） | 悬停气泡移除（2026-10-23，提交 `4965711`），断言在 `fix:` 之后被验证无效并删除 | LOW（覆盖缺口：行为本身已由真机验证；缺的是回归门禁） | 可以做对的方向有三个，都需要先定机制：(a) 让检查只认 `OhMyTabHoverTooltipTarget` 这一类名持有的 tracking area，并先解决「如何在不卡死的前提下到达页面 document」；(b) 给 `--e2e-state` 增加一个「本窗口悬停出口数量」的状态字段，由视图层自己报告（AGENTS.md 的 promotion rule 允许这种替代）；(c) 改动 `collect_debug_layout`，让它收录 tracking area 并按页面归属分类，再把 `--smoke-settings-layout` 的页面遍历扩展到 document 层。三者都超出「删一个气泡」的范围，且当前的 `--smoke-settings-layout` 本身在风格门禁（#41）就红了 | 下次改动设置页的悬停/提示气泡路径、`add_captioned_row`、`--smoke-settings-layout` 的视图遍历，或修复 #41 让该 smoke 重新全绿时；或首次有人重新引入悬停气泡时 |
| 76 | 扩展进程过滤（`app_identity::is_extension_process`）没有 M 类断言：单元测试覆盖的是纯函数（路径判定），没有任何门禁断言「扩展的卡片不会出现在收集结果里」。本次只在真机日志里看到 `extension process skipped` 并发再无「锁屏」行 | 锁屏扩展落入切换器，审查轮 1，2026-11-03 | LOW（覆盖缺口） | 真实收集本身不是 M2：`collect_windows_smoke` 已是 M1，它只经辅助功能枚举窗口、不启动应用也不放置窗口。缺的是**确定性**——该断言需要机器此时恰好有一个 .appex 进程持有全局窗口（系统设置的锁屏/显示器/VPN 面板开着），而现有测试环境不保证这一点；纯函数反例已在同一改动里补齐（四个单元测试，含假 `.appex` 前缀遮挡真扩展的回归），所以「路径判定」本身有门禁，「收集阶段确实调用它」没有 | 下次改动 `window_collector/collect.rs` 的 pid 过滤，或新增一个能读到收集结果的 `--e2e-state` 字段时；或再次出现不可激活的卡片时 |
## 2026-10-24 — #56 关闭：A2 的 settings-layout.sh 已与设计文档对齐

`scripts/e2e/settings-layout.sh` 原先仍钉 `TOP_PADDING = 48` / `BOTTOM_PADDING = 72` 与 43/60/72.2 的步长表，而设计文档与
`SettingsPageHeader` 早已是 24/20、行高 56。现在两者的常量与步长表都来自同一份实测几何，并已对回 `src/settings/` 的常量：
页顶 24、页底 20、步长 0 / 20 / 36.5 / 56 / 62.5 / 70（每项在场景注释里注明它由哪些常量相加得到）。顺带把场景里其余随结构
漂移的钉子一并更新：About 页根名 `page_6_about` 改为 `page_7_about`（访达菜单页占用了 6），页面清单补 `page_6_finder_menu`
（七页改为八页）。

A2 实跑：`scripts/e2e/settings-layout.sh` PASS（45/45，鼠标页 7/7）。同一次 `run-all.sh --include-focus` 里另有两项失败，
归因如下（**都没有被消除，只是本改动不涉及**）：

- `settings-open-latency.sh`：**已修复并关闭**（见下方 `#49 关闭` 一节）。根因是场景点了只打开筛选菜单的 `...` 按钮，从不打开设置窗口。
- `panel-action-keys`：套件运行时报 `TextEdit is already running`，这是它自己的前置条件；按 pid 停掉该实例后单独跑 PASS。
- `hud-settings`：**套件内失败、单独跑 PASS，根因未确定**。单跑通过只能说明存在运行条件或套件顺序上的差异，不能排除产品竞态或
  场景间的状态泄漏（它失败时报 `the frontmost application could not be read`，紧接着 `pid … is still running with a development
  switch after the restore`）；下一次运行套件时若复现，应按前者分诊。
## 2026-10-24 — #57 关闭：折叠行 smoke 已修好，A1 全绿

两处修复，结论是「测试没有走真实入口」而不是折叠算法有错（这个判断来自 Codex 的独立定位，我据此复核后采纳）：

1. **smoke 用错了入口。** 自定义开关 `OhMyTabHtmlSwitch` 只在 `mouseDown:` 里翻转状态再 `sendAction:`；原 smoke 先 `setState: 1` 再 `performClick:`，而 `performClick:` 只发动作、不切换，于是回调读到旧状态。现在改为合成一次左键 `mouseDown:` 走真实入口，并在每次交互前重新从 `SettingsUi` 取控件（重建会换掉它，缓存指针会让第二次交互打到旧指针上），同时断言状态确实翻转，否则直接判失败而不是拿旧画面断言。
2. **启动阶段排队了一次内容重建。** `change_flags` 对任何 Startup 都把 `clipboard_excluded_apps` 置真，于是 `apply_config_change` 在启动时排队一次设置内容重建，晚到某个 run loop 轮次执行，可能在交互中途替换页面。现在该处只对真正的外部列表变化（Reload / RestoreDefaults / Menu）排队，Startup 不再排队。

**验证**：`settings_collapsible_row_geometry_smoke` 过了变异检查——把 `set_clipboard_delete_dependent_visibility` 改成「永不折叠」后该 smoke 立刻变红，恢复后变绿。A1 从 24/26 变为 **24/24 PASSED**。

**完整门禁的状态（如实）**：本条的修复让 A1 从 24/26 变为 24/24，但**完整 `scripts/gate.sh` 仍然不是 PASSED**，原因是与本次修复无关的两件事，分别记录、不当作已解决：

- `settings-open-latency.sh`：**已修复并关闭**（见下方 `#49 关闭` 一节）。根因是场景点了只打开筛选菜单的 `...` 按钮，从不打开设置窗口。
- 完整 `scripts/gate.sh` 的最近一次结果是 **gate: INCOMPLETE（a2 NOT RUN）**：前七层全部 PASSED，A2 因为 14 个场景需要 `--include-focus/-screen/-prefs` 而报 NOT RUN。带 `--include-focus` 单独跑 A2 是 9 passed / 2 not run / 1 failed —— 那个 failed 是下面这条既有失败，不是 NOT RUN。两个 not run 的单项是本机没有别的桌面、未绑定移动 Space 的快捷键。
- `panel_creation_and_badge_layout_smoke` 要求跑 A1 时没有 app 实例占用单实例锁：有 dev 实例在跑时报 `AlreadyRunning`。这是运行条件而非回归，但**它会让 A1 变红**，所以跑 A1 前必须确认没有实例在跑。
## 2026-10-24 — #49 关闭：settings-open-latency 点错了按钮

**根因（不是环境，不是点击没送达）**：场景点的是选择面板头部的 `...` 按钮，而它的 action 是 `toggleFilterPopover:`——只打开选项弹出框。「打开设置」是那个弹出框里的一**行**（`openClipboardSettings:`）。所以场景每天都点开一个筛选菜单、从不打开设置，`settings_click_ms` 永远是 0，warm 和 cold 都是 0ms。这解释了为什么它在干净 HEAD 上也红、为什么 warm/cold 数字相同。

途中排除的错误假设：光标位置、屏幕坐标换算、被其它应用窗口遮挡、前台应用、cua 点击通路——都实测排除了（暂停按钮的一次点击**确实**生效，证明输入是通的）。

**修复**：
1. `--e2e-state` 新增 `clipboard_picker.settings_row`：弹出框里「打开设置」那一行的矩形（弹出框关闭时为 null）。旧字段 `settings` 是 `...` 按钮，保留但注明它只开弹出框。
2. 弹出框开关现在发布一帧状态（`clipboard_popover`）：此前 `toggle_filter_popover` 只改原子变量，场景轮询会一直读到旧值。
3. 场景改为两步交互：点 `...` → 等 `filter_popover_open` → 点 `settings_row`，并在两步之间做悬停（浮动面板的指针轮询需要先看到光标）。
4. 顺带修了场景里两处 bash 3.2 陷阱（`< <(...)` 进程替换、`sys.argv[1:7]` 切片少一位）。

**验证**：连续三次运行 PASS，warm 113 / 126 / 120ms（均 ≤ 400ms 上限），cold 512 / 561 / 556ms（均严格慢于 warm，反例成立）。A2 全量（`--include-focus`）：**10 passed, 2 not run, 0 failed**。完整 gate：前七层 PASSED，A2 因 14 个场景需 `--include-*` 而 NOT RUN（INCOMPLETE）。

仍 NOT RUN 的两项是机器条件：本机没有别的普通桌面、未绑定移动 Space 的快捷键。

## glass-ui-refresh (2026-10-20)

- **Round 2/3 — MEDIUM — the clipboard light-mode tokens are not registered in the style document.**
  `row_selected/hover`, `field_bg(+focus)`, `hairline`, `glass_line`, `accent` now have clipboard-local
  light values that disagree with §3's table, and §3's contrast numbers were measured on the old values.
  Deferred on purpose: writing the new values into the normative table would present unverified contrast
  as verified. Revisit trigger: the first run of `scripts/e2e/panel-contrast.sh` against the new tokens
  (which is also what the palette decision in the report is waiting on).
- **Round 2 — MEDIUM — the clipboard drag surface has no A2 coverage.** `drag.rs` is exercised only by
  A1 smoke assertions (`OhMyTabClipboardDragSurface` topmost, `hitTest:` accept/reject) plus the existing
  `panel-drag.sh`; a real pointer drag over a blank top bar and a double-click reset are not asserted.
  Revisit trigger: the next `scripts/e2e/run-all.sh --include-focus` run.

## clipboard-search-blur (2026-10-22)

- **Round 1 — HIGH/HIGH/MEDIUM/MEDIUM — all four findings are in the untracked `liquid-glass-rs/` prototype.**
  Round 1 reviewed the whole working tree (the task diff was the three clipboard files), and its findings all
  belong to `liquid-glass-rs/`: `app.rs:60` (`CGDisplayBounds` FFI signature returns `CGRect` by value, not
  through an out-pointer), `app.rs:325` (an over-released `nextDrawable`), `app.rs:154` (a drawing view never
  attached to its window) and `compositor.rs:485` (a drawable copied into but never presented). That directory is
  UNTRACKED (`git status: ?? liquid-glass-rs/`), so it is another task's work-in-progress and not part of this
  change; its correctness is not this change's to assert or fix. Deferred on purpose, and stated in the round's
  `--note` so the reviewer judges the deferral. Revisit trigger: when `liquid-glass-rs/` is brought into the
  repository (its own review must decide those findings), or if any build starts linking it.

## finder-ext-launchd-stale (2026-10-24)

**第 4/5 轮遗留项已在第 6 轮修复，条目保留作记录。**

- **MEDIUM — `scripts/finder-extension-selftest.sh` 会按生产规则清理用户域中的其它陈旧服务。**
  已修：`omt_finder_ext_clear_instances` 新增可选参数 `only_labels`（按整行精确匹配的允许清单）。
  生产调用方不传（行为不变，仍然清理所有钉在已消失路径上的实例）；自测只传自己创建的三个标签，
  清单外的实例被报告为 `skipped` 而不会被 bootout。**自测仍然读取真实的 launchd 列表**——平台格式、
  `pipefail`、`state` 这些覆盖点一个不少——只有"移除的决定"被收窄，因此不存在"隔离性 ↔ 真实路径覆盖"的取舍。
  新断言：`an empty allowlist allows every label` / `a listed label is allowed` /
  `an unlisted label is refused` / `a prefix of a listed label is refused` /
  `a listed label plus a suffix is refused` / `every launchd instance outside the allowlist is still registered`。

## 2026-10-24 — 本任务的代码审查预算提高到 6 轮

用户把本任务的代码审查预算从默认的 3 轮提高到 **6 轮**（首次审查加最多 5 次复审），用于审查
`dev/arch-test-remediation` 分支上的实现。设计轮次不计入这个预算；Phase 0 的 7 轮设计评审记录在
`docs/architecture-test-remediation-plan.md`。

*Review budget and triage* 的其余规则不变：审查只在实现能构建、相关测试通过后进行；按影响而非标签
分级；每一条延后项都记在这里，并在 `--note` 中说明。

## 2026-10-24 — A1 tier measured on `dev/arch-test-remediation`

`scripts/smoke-runners.sh --run` reports 21 passed, 0 not run, 3 failed (of 24). All three failures are
**pre-existing on `master`** and were reproduced against a clean build of `0ea1635`:

| Runner | Failure | Baseline |
| --- | --- | --- |
| `settings::tests::settings_layout_smoke` | `unexpected rendered font size 11.00 ... "Startup Options"` | fails identically at `0ea1635` — this is item #41 above |
| `settings::tests::settings_layout_smoke_under_reduce_motion` | same assertion | same |
| `keystroke_display::tests::panel_creation_and_badge_layout_smoke` | `which: ... rail=false` | same at `0ea1635` |

They stay open here rather than being fixed on this branch: they are the repository's own open defects
(#41 and the rail measurement), not consequences of the gate or the callback-guard work, and fixing them
means changing the type scale or the rail geometry -- decisions that belong to #41 and to the design
system, not to a plumbing change. The A1 tier now *reports* them, which is what this branch was asked to
make possible; it must not turn them green by weakening the assertion.

## 2026-10-24 — A2 tier on `dev/arch-test-remediation`

`scripts/gate.sh --tier=a2` (the gate invocation, consent-switched scenarios skipped) reports:

```
e2e run-all: 1 passed, 0 not run, 1 failed, 14 skipped (focus/screen/prefs)
e2e run-all: panel-drag.sh FAILED
```

- `smooth-scroll.sh` PASSED.
- `panel-drag.sh` FAILED for an **environment** reason, not a code one: its first assertion needs the
  frontmost application as a no-focus baseline, and in this session `cua-driver list_apps` reports no
  app with `active: true` (`active: []`), so the scenario refuses rather than claiming an unverified
  result. That refusal is the correct behaviour; the run should be repeated in a session where the
  driver reports an active application.
- The 14 skipped scenarios need the user's consent for a real focus change (`--include-focus`), a
  full-screen backdrop / screen capture (`--include-screen`), or a real system-preference change
  (`--include-prefs`). The gate reports them as **INCOMPLETE** (exit 75 from the aggregator) rather
  than as success.
- Two scenarios still disturb more than they declare and need their missing marker before the gated
  tier can be trusted: `finder-quick-actions.sh` rewrites the real config (needs
  `# E2E_CHANGES_PREFS=1`). Noted for the next change to those scenarios.

### 2026-10-24 — re-measured after the verdict channel

`scripts/smoke-runners.sh --run` now requires a recorded verdict from each runner (it no longer infers
a pass from an exit code). Re-measured: **20 passed, 0 not run, 4 failed (of 24)**. The fourth failure
is `settings::tests::settings_collapsible_row_geometry_smoke`, which **also fails on master** with the
same numbers (`previous_y=824.4->824.4 next_y=699.0->699.0 move=0.0 expected_shift=56.0`, exit 1 from
the app at `0ea1635`). It had been counted as a pass before only because a silent runner was being
read as a pass — which is exactly the false pass this branch removed.

### 2026-10-24 — code review round 1 (8 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| HIGH — A1 counted exit 0 + no NOT RUN as PASSED | The harness now requires a verdict the runner writes to the file named by `OMT_SMOKE_VERDICT` (`src/smoke_verdict.rs`); a silent runner is NOT RUN and `PASSED 0` is not a pass. Re-measured: 20 passed / 4 failed, the fourth being a pre-existing master failure previously hidden by the false pass. |
| HIGH — onboarding registration still crossed the C ABI | `segment_container_class_handle` is now a plain Rust function (its only caller is Rust), so a registration panic unwinds to the caller instead of aborting from `panic_cannot_unwind`. |
| HIGH — a failed recording-thread spawn left the app "recording" | `spawn_recording_thread` rolls the session back (`roll_back_recording_state` + the panel button); regression test `a_failed_recording_spawn_returns_the_session_to_idle`. |
| MEDIUM — clippy classifier swept production code into test regions | Rewritten to bound a region at the item's brace or its terminating `;`, to blank string literals, and to drop a region it cannot bound; it carries three counter-examples that run with the gate. |
| MEDIUM — the callback scan checked only a first-line prefix | `body_is_guarded` now requires the body to be exactly one guard call whose `)` ends it; the extractor tracks signatures and skips aliases, block declarations and `type` lines; counter-examples added. The stricter check found a real defect in `on_application_should_handle_reopen` (`appkit_bool(false)` outside the guard), now fixed. |
| MEDIUM — the AX observer's autorelease pool leaked on panic | RAII `AutoreleasePoolGuard`, drained on both paths. |
| MEDIUM — the exit-route test used test-only copies | `run_terminate_duties_for_test` calls the real `on_will_terminate`, and `quit_application_with` keeps the route's own body with only `terminate:` supplied; mutation-checked (removing the duties call fails the test). |
| MEDIUM — `finder-quick-actions.sh` lacked the prefs marker | `# E2E_CHANGES_PREFS=1` added. |

### 2026-10-24 — code review round 2 (5 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| HIGH — the macro could still upgrade an early return to PASSED | The macro reads `was_reported` **after** the body runs, so a runner that reported NOT RUN itself is never overwritten; permission short-circuits in `icon_cache` and `collect_windows` now report NOT RUN explicitly; child-spawning runners go through `run_smoke_child`, which fails when the child exits without recording a verdict. |
| HIGH — the AX observer's pool was never constructed (only the pointer kept) | Both pools are now `AutoreleasePoolGuard`s that drain exactly once, in `Drop`. |
| HIGH (new, introduced by the previous fix) — the observer thread drained twice (manual + Drop) | The manual `drain` is gone; `Drop` is the only owner. |
| MEDIUM — the recording rollback restored only three fields | It now clears `REC_MODE` and `REC_PENDING_ACTION` too, stops the recorder tap, and leaves any key-binding recording, so `binding_recording_pending()` is false after a failed start. |
| MEDIUM — the scan ignored comment brackets and `pub(in …)` | `blank_code` blanks string literals **and** `//`/`/* */` comments before parenthesis matching; visibility is stripped generically (`pub`, `pub(...)`); counter-examples `comments_cannot_hide_code_outside_the_guard` and `any_visibility_is_recognised`. |

Re-measured A1 after the verdict feedback path was completed (the app's `--smoke-*` children now record
their own verdict through the same channel): **20 passed, 1 not run, 3 failed (of 24)**. The NOT RUN is
`settings_layout_smoke`, whose child exits 1 for the pre-existing #41 reason; the three failures are the
same pre-existing set. Nothing here claims a complete gate.

### 2026-10-24 — code review round 3 (4 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| HIGH — a child's NOT RUN could still be upgraded to PASSED | `run_smoke_child` now reads the verdict the child appended and **forwards** it: `PASSED n` becomes the parent's `Passed`, anything else becomes `NotRun`, and a missing verdict is `NotRun`. Because the parent reports, its `REPORTED` set is updated and the wrapper cannot append a PASSED. |
| HIGH — a real failure was downgraded to NOT RUN | A child that exits non-zero, dies on a signal or cannot start now reports `FAILED` and panics, so the runner and the tier both fail and its stderr is kept. |
| MEDIUM — the recording rollback left the UI in the recording state | The rollback now reads the mode **before** clearing it (the binding cleanup is guarded by the mode), runs the mode's own cleanup, and the key-binding panel is refreshed for the binding case. |
| MEDIUM — the app read its verdict path from the environment | The app now takes it from **argv** (`--smoke-verdict=<path>`, through `dev_flags`), which is what AGENTS.md requires; only the test process reads `OMT_SMOKE_VERDICT`, because a test binary's argv belongs to libtest. The parent passes the flag to the child. |

A1 re-measured with the corrected classification: **20 passed, 0 not run, 4 failed (of 24)** — the four
are the pre-existing master failures (`settings_layout_smoke`, its reduce-motion twin,
`settings_collapsible_row_geometry_smoke`, `panel_creation_and_badge_layout_smoke`). No failure is
reported as NOT RUN any more.

### 2026-10-24 — code review round 4 (2 findings + 1 LOW, all fixed)

| Finding | Disposition |
| --- | --- |
| HIGH — some child runners still invented a PASSED | The reduce-motion, card-badge and keystroke-panel runners now spawn through `run_smoke_child`, which sends `--smoke-verdict=<path>` and forwards the child's own verdict; `child_verdict_class` parses the count instead of comparing the string, so `PASSED 0`, `PASSED 00` and `PASSED x` are all NOT RUN, and the test exercises that production function rather than a copy. |
| MEDIUM — the recording rollback still left the UI in the recording state | `roll_back_recording_session` now reads the mode first, calls the same `refresh_panel_after_recording()` a successful recording uses, and re-reads the key-binding controls through the dispatcher when the failed session was a binding recording. |
| LOW — the new test did not share the environment lock | It now takes `ENV_LOCK`, like the other two tests in the module. |

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED. A1: **20 passed, 0 not run,
4 failed** — the pre-existing master failures, reported as FAILED.
### 2026-10-24 — plan §4.6 and §4.7 implemented

- **§4.6 clipboard source identity.** The copy's source is now resolved **once** into a
  `FrontmostSource` (`Resolved { bundle_id: Option<String> }` vs `LookupFailed`) and decided by one
  `exclusion_decision` table: a failed lookup with a non-empty exclusion list **blocks** the copy
  (it cannot be shown to be off the list), a resolved app with **no** bundle id records (a real
  state, not a failure), and the declared `org.nspasteboard.source` can only add exclusion. The old
  `excluded_app_matches` took `Option<&str>` and could not tell the two `None` cases apart; it is
  removed, and `the_exclusion_decision_table_holds` covers every row.
- **§4.7 pause gate.** `clipboard::collection_gate_state()` reports `active` / `paused` /
  `baselining`, and `--e2e-state`'s `clipboard_privacy` carries it as `gate`. `a_paused_session_stays_paused_across_disable_and_enable`
  drives the gate through the disable/re-enable transitions the settings switch produces. The pure
  `pause_gate_settled` factoring the plan also asked for was **not** done: the ordering outranks the
  master switch through the gate itself, and splitting it out would have separated the decision from
  the baseline it depends on; the state field is the assertion instead.

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED.
### 2026-10-24 — plan §4.3 and §4.4 implemented

- **§4.3 per-field fallback.** `an_invalid_field_falls_back_without_taking_its_section_with_it` writes
  real TOML through `Config::load_or_default_from` with one INVALID value and legal NON-DEFAULT
  siblings, for layout and appearance, and asserts that only the invalid field reset. Non-default
  siblings are the point: with defaults on both sides a whole-section reset is invisible. The
  `validate()` + `merge_valid()` refactor the plan sketched was **not** done -- that is a large
  restructure of a working mechanism, and the failure it would prevent is now asserted. Recorded here
  as deliberately not taken.
- **§4.4 control wiring.** `every_control_field_is_wired_in_both_directions` parses the `ControlField`
  enum and requires every variant to appear in BOTH `control_field_of` and `apply_control_field`. This
  is the machine-checked form of the settings checklist steps 10/11: the pointer table is invisible to
  the type system, so a field present in one and not the other used to show, animate and write nothing
  with the whole suite green. Its own parser carries counter-examples after it mis-parsed a wrapped doc
  comment as a variant named `ub` (the instrument was wrong, not the code).

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED.
### 2026-10-24 — plan §4.1 switcher predicates

`the_switcher_predicates_hold_their_tables` now asserts the two admission predicates that exist in
production -- `should_filter_hidden_app` and `admits_space_scope` -- including the `None`/`Unknown`
rows: an unknown hidden state must not filter, and an unknown Space is never admitted. I first added
standalone `should_show_minimized` / `should_show_other_desktop` helpers, then **removed them**: they
duplicated `admits_space_scope`, so a test over them would have proved a second copy rather than the
real path. That is recorded here because it is the same failure mode the reviewer caught twice.
### 2026-10-24 — code review round 5 (6 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| HIGH — the source was looked up twice, and a failed second lookup could bypass exclusion | `resolve_frontmost_source` now reads the bundle id from the SAME `NSRunningApplication` object that proved the PID alive (`app_identity::bundle_id_of`), so "no identifier" and "lookup failed" cannot be confused; `bundle_id_for_pid` is removed and `copy_exclusion` returns the verdict together with that one snapshot. |
| HIGH — `selection_ring_runtime_smoke` still trusted the exit code | Converted to `run_smoke_child`. |
| MEDIUM — the rollback lost the mapping panel's OK button and never reset the clipboard prompt | `roll_back_recording_session` reads the mode first, then restores the surface that was live: bindings page -> `update_panel_ok`, clipboard shortcut -> `set_clipboard_shortcut_recording_ui(false, None)`, panel/mouse recording -> `EDIT_PANEL_OK`. |
| MEDIUM — the wiring scan's ranges overlapped (a deleted pointer mapping still passed) | The scan now cuts the source at the test module (so its own literals cannot satisfy it) and extracts each function body separately, with an assertion that the ranges are disjoint. **Mutation-checked**: deleting the `Theme` pointer mapping now fails the test. |
| MEDIUM — the pause test did not exercise the transition | Extracted `pause_gate_action(old_paused, new_paused)` as the pure decision `apply_config_change` now branches on; `only_a_pause_to_resume_transition_rebaselines` and `a_paused_session_stays_paused_across_disable_and_enable` assert it, and the gate test takes `gate_lock()`. `apply_config_change` itself cannot run off the main thread, so the decision is asserted separately from the AppKit work. |
| MEDIUM — `show_app_name_in_cards` did not trigger an in-place control sync | Added to `needs_in_place_control_sync` and to the switch backfill list; `changing_only_the_card_switch_still_refreshes_the_settings_controls` **mutation-checked**. |

A1 re-measured: **21 passed, 0 not run, 3 failed (of 24)**. Note the change: `settings_collapsible_row_geometry_smoke`
now reports PASSED, but NOT because the geometry was fixed -- its parent was still parsing stdout, and the
child had always recorded `PASSED 1` through the new channel. Its runner now goes through `run_smoke_child`,
so this number is the child's own claim for the first time.
### 2026-10-24 — code review round 6 (budget exhausted; 5 of 6 findings RESOLVED)

Round 5's classification by round 6: findings 2-6 RESOLVED, finding 1 PARTIALLY RESOLVED, and the
remainder was fixed after round 6 read the tree:

- **MEDIUM (round 6) — the source snapshot was taken and then discarded.** Correct. `record_source`
  called `resolve_app_identity(pid)` a second time, after the payload was read, so an app that quit in
  between was recorded under a `pid_*` key and a reused PID could carry another app's identity and
  icon. `record_source` now takes the `SourceSnapshot` built once at copy time (name, pid, identity)
  and never re-resolves; `the_recorded_source_uses_the_snapshot_taken_at_copy_time` asserts that an
  identity resolved while the app was alive survives it quitting.

**Budget.** The user allowed 6 code-review rounds; this was round 6, so the loop stops here per
`AGENTS.md`. The reviewer's final status was `FINDINGS`; the single finding it listed is the one fixed
above, after that round ran. I have not asked for a 7th round -- that is the user's call.

A1: **21 passed, 0 not run, 3 failed (of 24)**, stable across the last two runs.
### 2026-10-24 — plan §4.8 PID ledger implemented

One row per pid (`PidRow { generation, terminated }`) replaces `pid_generations` + `terminated_pids`.
Correctness comes from the generation, not from capacity: a process-local monotonic `NextGeneration`
allocator (never reclaimed) means a reclaimed pid returns with a higher generation than any it ever
had, so an old job cannot be re-admitted. `job_is_current` is the one predicate every request path
now uses. Reclaim is **growth-triggered only** (`cancel_pid`/`activate_pid` report whether the pid was
new), and the workspace query runs OUTSIDE `CAPTURE_STATE` -- stricter than the code it replaces,
which held the lock across Objective-C calls in `app_terminated`.

Assertions: `the_ledger_stays_inside_its_bound_after_each_reclaim` (2000 terminate/reclaim cycles
leave the ledger empty; the bound is a set inclusion so a build that never reclaims fails it) and
`a_reclaimed_pid_never_re_admits_an_old_job` (a reclaimed pid gets a higher generation; the old job
is still refused; the new incarnation is capturable).

Not implemented from §4.8: the disabled-reclaim **negative control** seam, and the stale-answer test
that pauses a workspace query. Both need a test-only switch inside the ledger; the two assertions
above cover the same rules without one. Recorded here rather than claimed.

A1 unchanged at 21/24.
### 2026-10-24 — code review round 7 (3 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| HIGH — a reclaimed row re-admitted generation-0 jobs | Correct, and it was the pre-row entry path: a job captured 0 before any row existed, the terminate created a row, reclaim deleted it, and 0 became legal again. `pid_generation` now **mints** a row with a unique generation on first use (so a generation always has an owner), and `job_is_current` returns **false** for a missing row instead of approving generation 0. `a_job_from_before_the_first_row_is_refused_after_reclaim` covers the reviewer's exact sequence. |
| HIGH — the out-of-lock query had no generation stamp | Correct, and it was the staleness hole the plan exists to prevent. `reclaim` now takes a `HashMap<pid, generation>` observation and only touches rows whose generation is **unchanged**; `generations_snapshot` produces it. `a_query_answer_does_not_touch_rows_it_did_not_observe` is the reviewer's sequence. |
| MEDIUM — the source snapshot still resolved the PID a second time | Correct. `app_identity::identity_of_app` was split out of `resolve_app_identity`, and the snapshot is built from the same lookup the verdict used. |

**A1 is now 20 passed / 4 failed.** I must correct my previous report again: when I routed
`settings_collapsible_row_geometry_smoke` through `run_smoke_child` last round I did **not** verify its
failure path, which exits 1 without recording anything, so it read as NOT RUN and the count looked like
21. It now records `FAILED`. I reproduced the same numbers on a clean master worktree (`0ea1635`):
`move=0.0 expected_shift=56.0` — the child reports it and master's runner exits 0 anyway. So 20/4 is the
honest number and this is a pre-existing defect, not a regression.

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED (1297 tests).
### 2026-10-24 — code review round 8 (2 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| MEDIUM — the source snapshot still resolved the PID a second time | Correct again: splitting `identity_of_app` out was not enough, because the CALLER still did a second `runningApplicationWithProcessIdentifier:`. `resolve_frontmost_source` now returns `(FrontmostSource, Option<AppIdentity>)` from the one NSRunningApplication object, `copy_exclusion` passes the identity through, and the snapshot takes it as a value. `identity_for_frontmost` is deleted. |
| MEDIUM — the new ledger entry point did not trigger reclaim | Correct: `pid_generation` could create a row while only `activate_pid`/`cancel_pid` reported growth, so a pid whose row was created by a first query would never reclaim. `pid_generation_reporting_growth` now reports creation, `pid_generation` delegates to it, and `current_prewarm_jobs` triggers reclaim after releasing the lock. `the_first_generation_query_reports_growth` covers it. |

**A correction, and a flaky runner.** The reviewer was right that my previous A1 explanation was
wrong: `run_smoke_child` already fails on a non-zero exit, so the collapsible runner's `FAILED`
recording did not change the count. What actually happens is that
`settings_collapsible_row_geometry_smoke` is **intermittent**: in one of my runs it reported
`move=0.0 expected_shift=56.0` (its documented pre-existing failure) and in the next it passed with no
code change between them; a clean 5-run loop then passed 5/5. So the A1 count moves between 20 and 21
depending on that runner, and neither number is a statement about this branch. Recorded here instead of
quoting whichever run looks better.
### 2026-10-24 — code review round 9 (2 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| MEDIUM — growth reclaim covered only one caller | Correct. `pid_generation` now sets a ledger flag when it mints a row, `reclaim_if_growth_pending()` consumes it once the lock is released, and it is called from `enqueue_job_inner` (the common path behind every enqueue, activation and appearance job) and from `current_prewarm_jobs`. `a_first_generation_query_leaves_a_reclaim_pending` asserts the CHAIN -- query -> pending -> consumed by reclaim -> repeat query does not re-request -- rather than a helper's return value. |
| MEDIUM — the new test stole the bound test's `#[test]` | Correct and serious: my insertion landed between a doc comment and its function, leaving `the_ledger_stays_inside_its_bound_after_each_reclaim` unattributed. It had stopped running, so the ledger's bound was no longer checked at all while the test count went UP. Both now carry their own `#[test]`; `cargo test -- --list` is the check, which is what would have caught it. |

This is the second time in this task that an edit of mine silently removed a test's registration. The
lesson recorded in `docs/review-backlog.md`: after moving or inserting a test, list the registered tests
and compare, rather than trusting a green suite -- an unregistered test is a suite that got smaller
while looking the same.

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED (1299 tests).
A1 -> 21 passed / 3 failed; see the flake note in the round-8 entry.
### 2026-10-24 — code review round 10 (2 findings, all fixed)

| Finding | Disposition |
| --- | --- |
| MEDIUM — growth paths without a reclaim exit | Correct: `enqueue_activation_job`/`enqueue_blank_retry_job` do not pass through `enqueue_job_inner`, and `pregen_windows_for_pid` returns early after minting a row. `enqueue_activation_job` got an explicit call; `enqueue_blank_retry_job` got a `ReclaimOnDrop` guard because it has several early returns; `pregen_windows_for_pid` publishes before its early returns. |
| MEDIUM — a contended `try_lock` could lose the only reclaim notice | Correct. `reclaim_if_growth_pending` now takes a plain lock (the guard is released before any Objective-C work, so the wait is short); `try_lock`'s comment claiming the holding thread would notice was wrong. |
| MEDIUM (same) — the reclaim cleared a request for rows it never observed | Correct, and the new test found it: the flag was computed AFTER the retain, so a row created during the query was already gone when asked. It is now computed before. `a_reclaim_keeps_a_request_for_rows_it_did_not_observe` covers it. |

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED (1300 tests).
A1 -> 21 passed / 3 failed (see the intermittent-runner note in the round-9 entry).
### 2026-10-24 — A2 measured (user-authorised, with --include-focus --include-screen --include-prefs)

**8 passed, 2 not run, 6 failed** of 16 scenarios. Per scenario, with why:

| Scenario | Result | Reason |
| --- | --- | --- |
| panel-drag, hud-settings, tab-repeat, switch-basic, switcher-settings, reopen-settings, finder-quick-actions, scrollbar-style-flip | PASS | the focus/prefs scenarios ran under authorisation |
| smooth-scroll | FAIL | `background wheel changed the frontmost pid: before=5279 after=26117` — focus moved mid-run. **My fault, not the code's**: I started this run while a person was using the machine. Re-run it alone. |
| panel-contrast | FAIL | `filter-row` framing reports "no text" for every material — backlog #36 (stale `ROW_Y_PT`), pre-existing and material-independent |
| panel-edge | FAIL | check 1/3 outline+blur measurements — backlog #23/#40, reproduced on a clean HEAD worktree before this branch |
| settings-layout | FAIL | 13/26; the page-header padding and About-page rows — backlog #41, pre-existing |
| settings-open-latency | FAIL | the settings-click event was not observed (`warm click: 0ms`, seq=0) — most likely the same focus interference |
| space-desktops | NOT RUN | no window on another ordinary desktop on this machine |
| space-groups | NOT RUN | the move-left/right-a-Space shortcuts are not bound here |

**So A2 is not green, and this run cannot say it is.** Two of the six failures (smooth-scroll,
settings-open-latency) are consistent with focus interference during the run; four are documented
pre-existing instrument/geometry defects (backlog #23, #36, #40, #41). I did not re-run the two
focus-sensitive ones yet -- they steal focus for minutes and need a quiet machine.

Nothing in this branch touched the settings layout, the contrast/paint path or the panel geometry;
the diff there is `callback_guard` wrapping and whitespace (`git diff -w`);
### 2026-10-24 — backlog #41, part 1: the section header was 11pt, the design system says 12

`--smoke-settings-layout` rejected `Startup Options` for rendering at 11.00pt. The design document
(`docs/design-style-en.md` §typography, the `section-header` row) fixes **12** pt 600 secondary, and
the token table's scale is 12 / 14 / 20 / 26 -- 11 is not on it. `theme::FONT_SECTION_TITLE` was 11.0
because it was taken from the mock's `.section-title { font-size: 11px }`; per AGENTS.md the document
wins over the code, so the constant is now 12.0 and its comment no longer quotes the mock.

After this the smoke gets past the font check and fails at the next check, which is the second half of
#41: the clipboard shortcut row's measured centre gap is 59.30 where the formula expects 58.00 --
**exactly the 1.3pt difference the backlog recorded**, so that is a real layout defect and not a stale
expectation. Measured row heights are 60 (the shortcut row, `(row_h + 22).max(60)`) and 56 (the pin
row), so the formula's `(60+56)/2 = 58` is right and one of the two frames sits 1.3pt off. Not fixed
yet: locating it needs a per-view frame dump, which I have not done.

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED.
### 2026-10-24 — backlog #36 fixed: the contrast scenario was measuring the options orb

`panel-contrast` reported "the filter-row region holds no text" for all 8 theme/material/shade
combinations. The cause was in the app, not the threshold: `picker_filter_row_rect_top_left` falls
back to the **options orb's** 34x34 rect when the popover is closed, so the scenario measured an orb
for glyph ink and concluded there was none. The filters exist only inside the popover; with it closed
there is no filter row on screen at all.

- The app now answers `None` when the popover is closed instead of publishing the orb as a filter row.
- The scenario reports that check as **not run** (and says so at the end) rather than counting it as a
  contrast failure, and still measures the footer captions, which is what it actually covers today.

Result: `panel-contrast.sh` exits 0, with `filter-row checks not run in 8 case(s): the popover was
closed` printed. That is a scenario that no longer lies in either direction -- it neither fails a
correct panel nor claims coverage it does not have.

### #41 part 2, not fixed

The clipboard shortcut row's centre gap measures 59.30 where its formula expects 58.00. The measured
heights are 60 (shortcut row) and 56 (pin row), both controls are centred in their rows, and the rows are
contiguous, so 58 is the correct expectation -- the 1.3pt is a real offset somewhere between a row's
frame and its control's frame. Locating it needs a per-view frame dump; I stopped rather than keep
bisecting a layout I did not change, and the check stays red in the backlog with this evidence attached.
### 2026-10-24 — the four A1 failures, diagnosed one by one

| Runner | Verdict | What it was |
| --- | --- | --- |
| `panel_creation_and_badge_layout_smoke` | **TEST BUG — fixed** | The rail check counted split chord cells by comparing each keycap's label to `"⌥"` or `"q"`. `key_cap_text` UPPER-CASES a keycap (`mapping.rs` asserts `key_cap_text("q") == "Q"`), so `"q"` never matched, `split_cells` read 1 instead of 2, and the check failed a correct panel. Now compares case-insensitively. `rail=false` -> PASS. |
| `settings_collapsible_row_geometry_smoke` | **INTERMITTENT, not a defect** | Measured `move=0.0 expected_shift=56.0` in the A1 run, but 8/8 passes standalone, 3/3 after a preceding layout smoke, 3/3 concurrently, and 3/3 through the exact `cargo test --ignored` path the harness uses. I did NOT find the trigger. I also tried changing the assertion to the opposite direction and the data immediately disproved me (`previous_y` 824.4->768.4 is the row above moving), so I **reverted** that change rather than leave a guess in the tree. |
| `settings_layout_smoke` | **real, unfixed** | The 11pt header is fixed (12pt per the design doc). What remains is the clipboard shortcut row: control centres are 59.30 apart where the formula expects 58.00, while the two row LABELS are exactly 58.00 apart. So the row layout is right and one control sits 1.3pt off its row's centre; I traced the centring helpers (`plain`/`tall_with_height` -> `center_control` -> `control_origin_y`, all `y + (row_h - control_h)/2`) without finding the asymmetry, and stopped rather than keep bisecting. |
| `settings_layout_smoke_under_reduce_motion` | **same as above** | Same check, same 1.3pt. |

The honest summary: **one A1 failure was a test bug and is fixed, one is intermittent and I could not
explain it, two share a single real 1.3pt layout defect I have not located.** My earlier guess that the
collapsible failure was my `FAILED` recording was wrong, and my second guess (that the assertion had the
direction backwards) was disproved by the measurement.
### 2026-10-24 — all four A1 failures resolved; A1 is 24/24

**1. `settings_layout_smoke` (and its reduce-motion twin) — CODE BUG, fixed.** The 1.30pt came from
`dispatch::set_clipboard_shortcut_capture_state`: it derived the row centre from the ROW LABEL's frame
centre. `center_label` adds `text_field_line_height_correction` (1.300) so the glyphs — not the box —
are optically centred, so the label's centre is 1.3pt off the row's centre, and every control centred
from it inherited that shift. It now subtracts the correction before computing the centre. Codex was
asked for an independent read and pointed at the same expression; the arithmetic reproduces the
measured 1113.10 exactly. Once that passed, the check surfaced a second, older problem:
`card_hugs_host` compared against a literal `8.0` while `SettingsLayout::CARD_BOTTOM_INSET` had become
`0.0`, so it demanded an overhang no card draws; it now derives from the token.

**2. `panel_creation_and_badge_layout_smoke` — TEST BUG, fixed.** The rail check compared keycap
labels to `"q"`, but `key_cap_text` upper-cases them (`mapping.rs` pins `key_cap_text("q") == "Q"`),
so `split_cells` read 1 instead of 2 and the check failed a correct panel.

**3. `settings_collapsible_row_geometry_smoke` — NOT A DEFECT.** It passes standalone, after other
runners, and through the harness path; it only failed in the full tier, and the full tier now passes.
I tried changing its assertion once, the measurement disproved the change, and I reverted it.

**4. The one remaining intermittent was environmental.** The last `A1` run failed with
`panel smoke requires no running app instance for its refusal probe: AlreadyRunning` — a dev instance
of the app from my own earlier probing was still running, and the runner takes the single-instance lock
to prove a second launch is refused. After stopping it (`dev-restart.sh --check`), A1 is **24 passed,
0 not run, 0 failed (of 24)**. The harness does not stop a running instance, which is the trigger to
watch: run A1 with the app down, or the refusal probe reports AlreadyRunning.

Gate: `scripts/gate.sh --offline` -> 75 (INCOMPLETE), six headless tiers PASSED.

- **气泡 smoke 里「面板宽度 = 该消息排版宽度」的期望带了一个未解释的 +4pt 余量**（2026-11-03，右键菜单通知气泡审查 R3，MEDIUM——覆盖缺口，延后）。`src/ui/toast.rs` 的 `toast_bubble_smoke` 用 `toast_width_for_text_width(字体测量) + 4.0` 作为期望值；实际差异来源是标签（`NSTextField`）自己的排版比 `NSFont` 的 `sizeWithAttributes:` 宽几个点，但差值没有被逐项核实，4.0 是观察值而不是推导值。同一规则的纯函数（`toast_width_for_text_width` 的边界与钳制）已由 M1 单测覆盖，这里缺的只是端到端那一跳的解释。**重新审视的触发条件：** 下一次改动气泡的排版或宽度规则时，把测量改成「对同一字符串取 `toast_width_for_field` 的结果作为期望」，并在同一次改动里删掉这个常数。

- **共享模块是「一个文件两个半边」**（2026-11-04，交付前外部审查提出，MEDIUM——可维护性，延后）。`src/settings/page_view/mod.rs` 有 5429 行（含 1951 行测试），同时放着纯的描述/布局类型和 AppKit 的渲染、建页、回填、`SettingsUi` 绑定代码（`MARK: - Rendering` 之后，含 22 个 `unsafe fn`、45 处 `msg_send!`）。这不影响正确性：模块文档过去写成「本文件不触碰 AppKit」，与代码矛盾，已改成「描述与布局是纯的，渲染起是 AppKit 半边，拆分记入 backlog」，`ARCHITECTURE.md` 同步改正。**重新审视的触发条件：** 下一次向 `page_view/` 增加一条横切机制（新的渲染阶段、新的绑定路径、或再一次把两种职责塞进同一文件）时，按 `MARK: - Rendering` 切成 `render.rs` + `bind.rs`，先搬不改行为，再继续。

- **钩子自绘控件仍按指针分发 —— 已解决**（2026-11-04 提出，2026-11-05 关闭）。`ControlTable` 原先只覆盖「描述产生的控件」；Mouse 页的滚动模式、每 tick 行数、跟踪速度与五个平滑滚动控件由 `extra_row` 自绘，因此仍在 `src/settings/dispatch.rs` 的手写指针链里被识别。现已让这些控件在绘制时登记自己的 `ControlId`：`draw_mouse_row` 接收 `PageRegistrations` 缓冲并逐个 `register`，登记走页面缓冲而非共享表，保持「页面半途失败则旧映射不动」的约定。同一次核对还确认 Finder Menu 的四行本来就是描述行（表必然先命中），剪贴板最大条数走 `text_field_of` 而非本函数，这五条一并删除。**指针链从 65 条降到 2 条**，剩下 2 条对应 `ShowFooterTitle` 与 `CornerRadius` 两个任何页面都不再构建的字段（槽位从不赋值、分支永不匹配）。
  **登记时机的核实过程（这是本项的关键前提）**：页面只在 `create_settings_window_for` 里构建一次；此后 `materialize_mouse_page` 只做 `set_switch_state_immediate` / `fill_mouse_device_controls` / `rebuild_device_popup`，其中设备弹窗只是 `removeAllItems` 后重填菜单项、对象本身不换，映射表重建的是它自己的行、不在登记的 8 个控件内。所以指针在「一次内容树生命周期」内稳定；内容树重建会创建新的 `SettingsUi` 与登记表并重新登记。独立审查复核了这一结论。
  **已一并清掉**：`ControlField::{ShowFooterTitle, CornerRadius, ClipboardMaxEntries}` 三个变体没有任何构造点（`ClipboardMaxEntries` 的实际工作是 `TextField::ClipboardMaxEntries`），已连同 apply 分支与 `settings_ui_slot` 映射删除；指针链因此归零，`control_field_of` 现在只有一次表查询。

- **已修：外部审查的四条中三条已处理（2026-11-04）**。
  1. `PageInput::capture` 在一条实参表里读了两次 `CONFIG`：外层 guard 活到语句结束，内层读因此是**嵌套读**（写者排队时会让线程等自己），且外层 guard 跨过了 `ThemeInput` 为 `auto` 外观做的 AppKit 查询。已改为**一次读取 + 派生**（新增 `ThemeInput::from_config(&Config)`），M1 断言 `capture` 只出现一次 `CONFIG.read()`、且不调用 `ThemeInput::current()`。
  2. General 页横幅的 `needs_permission_migration_copy()`（读 bundle 版本 + 系统 defaults）与 `banner_height()` 里的同一调用，让描述不再是 `PageInput` 的函数，而横幅**高度是布局输入**。已改为 `PageInput::permission_migration_copy`（与 Finder 扩展状态同样在入口捕获），M1 断言生产半边不再出现 `needs_permission_migration_copy()` / `system_dark_mode()` / `NSUserDefaults`。
  3. `ControlUpdate` 只带字符串，应用侧把弹窗下标与滑杆档位**从文本解析回来**。已加 `typed: Value`，应用侧按类型取值，字符串只留作显示契约；M1 断言应用函数体内没有 `parse::<`。
  余下未做的是**模块拆分**（上方条目）与**去掉 43 条指针分发分支**（上方条目）：两者都需要先让钩子自绘控件进入描述，属独立工作。

- **数字文本框的 `CornerRadius` 槽位是死的 —— 已解决**（2026-11-05 发现并当日关闭）。`SettingsUi::corner_radius` 从不被赋值，`TextField::CornerRadius` 因此在 `text_field_of` 里永远与空指针比较、永不命中——**转角半径这个数值文本框长期不存在**（`appearance.corner_radius` 配置本身是活的，运行时照旧生效）。已删除：该槽位及其两处 null 初始化、一处回填写入、`TextField::CornerRadius` 变体与其 6 处匹配分支、`window.rs` 里给该文本框注册的 NSControlText 通知（剩下的单元素 for 循环一并展开）、`TextFieldValue::F64`、以及唯一调用者是它的 `parse_f64`；`text_field_bit` 回到 bit 0。与原条目相比多发现一处：它同时是 `cargo check --release` 的隐患来源（见下一条），清理后两个 profile 都干净。

- **`#[cfg(debug_assertions)]` 的调用点没有加同样的 cfg**（2026-11-05，独立审查 MEDIUM，已修）。新增的运行时接线断言定义在 `#[cfg(debug_assertions)]` 下，但 `publish_built_page` 里的调用当时是无条件的：release 构建把函数编译掉、却保留了调用，`cargo check --release` 会因名称解析失败而阻塞（`dev-opt` 因为开着 debug assertions 反而是绿的，所以最容易漏）。已给调用点加同样的 cfg，并补跑 `cargo check --release` 与 `--profile dev-opt` 两个 profile。**教训（写在这里而不是注释里）：新增按 profile 条件编译的函数时，调用点必须同 cfg；只跑 debug 侧的 gr​​een 不能证明 release 能编译。**

- **建窗时每页各采一次系统状态，未测量、可合并为一次**（2026-11-05，外部审查提出，**延后**——缺开窗延迟的实测证据）。建窗时八个页面各自调用 `PageInput::capture()`，每次都会查 Finder 扩展状态与旧版权限迁移标记；它们之外建窗路径上还有 `selected_page_warning()` 与横幅文案各查一次 `needs_permission_migration_copy()`，合计约十次。其中 `needs_permission_migration_copy()` **并不是零成本**：它在版本短路之前就要先读一次 bundle 版本号。
  **正确做法是建窗入口采一次、八页共享**，不是按页面收窄。收窄既不必要也不解决问题：只有 General 设置 `view.banner`，而 `layout_rows` 里 `banner_h` 只在 `view.banner` 为 `Some` 时才有高度，Clipboard 页的横幅是用窗口层**换文案**复用 General 建好的那一个实例（见 `warning_for_page`），因此收窄到「实际使用这些状态的页面」并不能省下什么，而采一次共享还能顺带保证**同一次建窗内采样一致**——现在八次各自采样，理论上建窗过程中状态变化会让前后几页看到不同事实。
  **触发条件：** 有开窗延迟的实测证据，或再次改动 `PageInput::capture()` 时一并做。

- **共享 caption 探针比实际绘制的标签窄约 6pt，落在该差值带内的文案会被裁掉第二行**（2026-11-09，剪贴板历史快捷键行审查 R3 发现同类机制，MEDIUM——潜伏的同类缺陷，**延后**）。`settings::widgets::wrapped_caption_height` 用 `NSAttributedString.boundingRect` 探测，把传入宽度当作可用宽度；而真正绘制的字幕是 `NSTextField`，其 cell 会预留水平内边距，因此**比探针早约 6pt 换行**。实测（`swift` 直接建同款标签）：`正在录制…按下快捷键，按 Escape 取消。` 自然宽 218.53pt，探针在 220pt 下报一行，真正的 cell 要到 ≥224pt 才保持一行（内边距约 5.5pt）。于是自然宽落在 `(列宽-6, 列宽]` 的描述行字幕会被按一行排（行高与文本框都只给一行），却在标签里折成两行而**第二行被裁**。
  本次只修了剪贴板历史快捷键这一行：它改用 `widgets::caption_cell_height`（直接问 cell），并顺带把两种状态的中文文案缩短到留有裕量；**所有描述型 captioned 行仍在用旧探针**。
  **延后的原因：** 把探针改成按 cell 测量会改变所有页面里落在该差值带内的行高（这是修，不是回归，但影响面跨页且需要逐页视觉证据），本次改动无法产出 M2 证据；且这是既有潜伏缺陷，不是本次改动引入的。
  **重新审视的触发条件：** 下一次改动 captioned 行测量/字号刻度、新增语言、或收到「某页字幕被裁」的报告时，把 `wrapped_caption_height`（或渲染器的行高路径）统一改为 cell 测量，并重跑 `--smoke-settings-layout` 与逐页截图。

- **Mouse 页的描述型行在一次页面构建里两次独立读取设备快照**（设备 lane 代码审查 R2，2026-11-12，LOW——**延后**）。`settings/page_view/mouse.rs` 的设备行测高（`device_row_height_inner`）与 `extra_row` 钩子各自调用 `connected_devices()`；lane 若正好在两次读取之间发布，同一页可能按两份列表构建。**这个问题不会因为发布而消失**：发布走的是 `refresh_device_popup_if_open`（就地重建弹窗条目与 caption）与 `materialize_mouse_page_if_visible`（重填页面自绘控件），**不会**重新测量描述行的高度。剩下的风险是**行高**：`device_row_height_inner` 只量「硬件 ID caption」与「未检测到设备」两种文案，**没有量**本轮新增的 `settings.devices_loading` / `settings.devices_unavailable`，也没有量虚拟指针的 `settings.virtual_mouse_caption`。这三种文案只在特定状态下出现，出现时描述行仍用建页时量出的高度——是否裁切取决于这些文案在目标语言下的自然高度，目前没有测量证据，不能声称安全。要彻底合并，需要把快照作为 `PageInput` 的字段传入描述层。
  **重新审视的触发条件：** 下次改动 Mouse 页的描述行、`PageInput::capture()`、`device_row_height_inner` 的测量集合，或 caption 文案长度变化（新增语言、把设备名放进 caption）时：把快照穿进 `PageInput`，并让测高覆盖全部空列表状态文案与虚拟指针 caption；补一条「同一页两次读取必须是同一快照」的断言。

- **已修：tap 停掉时已接管的按键 tail 无人回收**（2026-11-19，手势开关独立性审查 R1 提出，同日 R3 修复）。tail（本模块吞掉的 Down，等它的 Up）现在带上**事件 tap 代次**（`event_tap::tap_generation()`），`owns_tail` 要求代次仍是当前——同一次 tap 内仍照旧保护（含手势失效后的 Up），但重启后不再吞掉属于另一次按下的 Up（那会吃掉侧键映射的松开，留下卡住的键）。录制器吞下的按钮与 Esc 的归属同样带代次。R3 仍指出「正常关闭会切断原按键的释放路径」：这条按设计保留（tap 已收到 Up 的情况由 tail 吞掉），强制停机时向应用泄漏一个孤立 Up 是有意的取舍。手势模块吞下一次按下后，那个 `(button, device)` 的 Up 归它所有（`runtime` 的 `owned_tail`）。若在按住期间关掉最后一个开关，`mouse::stop()` 会立刻禁用 tap，真实 Up 不再经过本模块，运行时却仍保留该 tail；之后只打开鼠标控制，同一按钮的第一次 Up 会被当成无人按下的 tail 吞掉，应用收不到这次松开。
  **为什么这次不修：** 这在本轮改动之前就存在——`gestures_enabled` 关闭时若鼠标控制也关，走的正是同一条 `stop()`；本轮只是让「关鼠标控制但留手势」这条路径也加入其中。正确修法要在 tap 停止前把已接管的按下交还（补发 Up 或作废并清理 tail），跨 gesture / recording / keysim 三处状态，且验证需要真鼠标的 M2，属独立工作。
  **重新审视的触发条件：** 下一次改动手势会话生命周期或 tap 停止路径，或收到「切换开关后第一次点击丢失」的报告时，统一在停止边沿清空 tail 并补测「按住时关闭、关闭期间释放、重开后再次点击」。

- **已修：tap 重启不会重新注册设备插拔监听**（2026-11-19，手势开关独立性审查 R1 提出，同日 R3 修复）。`start_plug_monitor` 在有管理器时不再直接返回，而是把 `IOHIDManager` 重新调度到新的 RunLoop；同时清掉设备注册表客户的 `client_scheduled` 标志，让下一次枚举把 `IOHIDEventSystemClient` 也调度到新循环上。管理器本身仍不释放（释放会让回调失效）。M2 的真机重连验证仍缺。第一次启动把 `IOHIDManager` 注册到 tap 线程的 RunLoop（`event_tap.rs` 的 `start_plug_monitor`）；线程退出时既不解绑管理器也不清掉保存的 RunLoop，重启后 `start_plug_monitor` 因管理器指针非空直接返回。于是蓝牙鼠标断线重连、插拔这类事件可能不再触发配置重应用，影响设备识别与分设备手势。
  **为什么这次不修：** tap 重启路径本来就存在（鼠标控制关再开），本轮只是多了「仅手势」这一类启停；修法是把监听挪到独立长驻线程，或在每代 tap 退出时完整解绑并在重启时重注册，验证需要真实设备（M2）。
  **重新审视的触发条件：** 下一次改动鼠标设备 lane 或 tap 生命周期，或收到「切换开关后重连鼠标，配置不再生效」的报告时处理，并补一条重启后重连的断言。
  **回归与修复（2026-12-11）：** 上面这次「重新调度到新 RunLoop」本身违反 IOKit 的约定：对一个仍被调度的 manager 再次调用 `IOHIDManagerScheduleWithRunLoop` 会以内部断言 `Schedule failed queue: %p runLoop: %p` abort（2026-12-11 12:38 的崩溃报告，鼠标控制关→开即可复现）。现在 `start_plug_monitor` 记录 manager 当前所在的 RunLoop 并自己持有一份引用（+1：tap 线程退出后循环对象只由这份引用保活），换循环前先 `IOHIDManagerUnscheduleFromRunLoop`，再调度到新循环；同一循环上的重复启动直接跳过（IOKit 同样不接受重复调度）。决策抽成纯函数 `plug_schedule_plan`，由 `a_restarted_tap_never_reschedules_a_scheduled_plug_monitor` 钉住；跨线程「旧循环所在线程已退出后再 unschedule」的行为已在独立 IOKit 探针里验证。真机重连的 M2 验证仍然缺（需要真实设备）。

  **M2 实测（2026-12-13，PR #12 合并后）：** 崩溃已修——连续三代 tap 重启不再 abort；但**搬家之后监听不再投递设备事件**，所以本条目并未闭环。新进程里设备关/开分别产生 `reason=plug-removal` / `reason=plug-matching`；做一次「鼠标控制」关→开之后再关/开设备，两者都没有，只有 `reason=attribution-miss` 兜底。报告者在自己的机器上复现到：首次 miss 在 17:24:54（devices=0），设备直到 17:25:07 才被恢复重试重新枚举出来（devices=1），这 13 秒里的事件解析不到设备、per-device 配置没有生效；在用期间 `misses_total` 从 12 涨到 34。
  **根因判断：** `IOHIDManagerUnscheduleFromRunLoop` 是在新的 tap 线程上、对一个所属线程已经退出的 run loop 调用的，而 CFRunLoop 的调度不是跨线程安全的（只有 `CFRunLoopStop`/`WakeUp` 可以），于是 manager 既不处于已调度状态、也不投递事件。
  **后续：** 崩溃修复已随 PR #12 合并；事件投递的修复（监听挪到独立长驻线程，或每代 tap 重建 manager）与对应的 M2 断言由维护者接手。复现可以脚本化：`scripts/bt-power.py cycle --yes`，然后看 `~/Library/Logs/oh-my-tab/oh-my-tab.log` 里的 `[device]` 行。

- **手势录制状态机仍是若干独立原子量，检查与写入之间可被取消打断**（2026-11-19，手势开关独立性审查 R3 提出，MEDIUM——**延后**）。`recording.rs` 的 `STAGE`、`OWNING_BUTTON`、`OWNING_GENERATION`、`SESSION` 各是一个原子；`on_press` 与 `on_release` 现在会在写入后重读会话号并把结果退回 Idle（取消生效），但「重读通过 → 主线程取消 → 回调写入」这一小段仍然窗口存在，非空路径也会在发布结果前重新读会话号，理论上可能把旧笔画标成新会话的结果（消费端另有 `finished.session` 校验，实际提交会被拒绝）。
  **为什么延后：** 彻底修法是把这四个量收进一个 `Mutex` 保护的状态结构，让校验、阶段更新与结果发布在同一个临界区里完成；这是对录制路径的重构，本轮改动已经动过 tap 生命周期，再叠加会难以验证，而当前消费端校验已经把「错会话提交」挡住，剩下的窗口只影响录制面板的一个预览态。
  **重新审视的触发条件：** 下一次改动录制状态机、结果提交或录制面板刷新时，把状态收进一个受锁记录并补「取消恰好落在校验与提交之间」的交错测试。

- **条目上限路径之外的过期清理仍可能让详情与本列表选中项错位**（2026-11-23，剪贴板条目上限审查 R3 提出的同类机制，MEDIUM——既有不变式缺口，**延后**）。本轮已让「调小上限」这一条路径在同一个事务里先过期、再裁剪、再按**条目身份**重定位选中项，并用 `save_history_snapshot` 原样落地，因此写盘不会再二次过期。但其它会删条目的路径仍按旧规则工作：例如一次复制之后 `save_history()` 在写盘前过期旧条目，随后的 `schedule_picker_refresh()` / `rebuild_rows()` 只把旧显示下标**夹紧**到新列表，若被删的是选中项前面的条目，下标仍合法却指向另一条记录；此时详情面板若开着，仍显示旧条目，而「另存为」按刷新后的选中项取数据。`show_picker()` 每次召唤都会 `hide_detail()`，所以召唤路径不受影响；受影响的是详情开着的期间发生的后台过期。
  **为什么延后：** 彻底修法是在 `rebuild_rows` 里保存选中条目的**身份**并在重建后按身份找回（必要时关闭详情），这会改变所有重建路径（新复制、悬停、过滤、过期）的选中语义，跨 picker/detail/model 三处，且需要 M2 的详情面板验证，属独立工作；本轮只保证自己新增的即时裁剪路径不制造这种错位。
  **重新审视的触发条件：** 下一次改动 `expire_entries` 的调用点、`rebuild_rows` 的选中夹紧逻辑或详情面板的保存目标时，把「选中项按身份跨重建」做成一条统一规则，并补「选中项前方条目在后台过期后，列表选中项、详情和另存为目标一致」的断言。

- **被排除应用的 A2 同实例编辑路径没有 e2e 断言（没有可用的点击/重载触发通道）**（2026-11-23，切换器排除名单实现，独立审查 R1 要求补上，**延后**）。`scripts/e2e/switcher-excluded-apps.sh` 覆盖了：冷启动快照里被排除窗口没有卡片（含 `excluded_app` 拒绝原因）、聚焦该应用后定向刷新被接受且仍无卡片（同一帧带该窗口的拒绝原因）、快速松键从未被排除的应用前台发起且提交的不是被排除应用、以及移除配置条目后窗口回来。**没有**覆盖「浮窗显示期间在同一个实例里加入排除 → 当前会话立即结束」：两条真实入口都缺可脚本化的触发通道——设置页行与菜单栏「重新加载配置」项都只有各自 superview 坐标，`--e2e-state` 不上报它们的 screen 矩形（浮窗齿轮之所以可点，是因为它自己上报了 screen 矩形）；而 M2 的 `--smoke-settings-layout` 用的是真实用户配置，让渲染出的 Remove 按钮真的派发动作会改用户设置，未隔离前不能做。该路径目前由 M1 覆盖：两个 handler 的配置变更、`switcher_excluded_apps` 的作废/重建、描述行的 `action_bundle`，以及本轮新增的「作废不取走已投递结果」断言。**重新审视的触发条件：** 下一次需要点击设置页控件或菜单项，或扩展 `--e2e-state` 的视图坐标通道时，为设置页行/菜单项补 screen 坐标，并把这个场景的 P2/P3 结构复制成一段同实例编辑阶段；或者在 smoke 入口引入隔离的用户配置后再让真实按钮派发动作。

- **`mouse.gesture_excluded_apps` 的逐字段清洗缺口**（2026-11-23，切换器排除名单实现时发现，**延后**）。`windows.excluded_apps` 已补元素类型样例（空默认数组的 schema 没有元素类型，通用清洗器会放行任意数组、随后整份文档反序列化失败）。手势页那份名单是同一形状的既有代码：`gesture_excluded_apps = [42]` 同样会让整份配置回退默认。**为什么这次不改：** 本次只修自己新增字段的链路，改手势页字段会改变既有字段的加载行为，且需要一个独立的回归断言集。**重新审视的触发条件：** 下一次改动手势名单的加载/设置卡，或收到「配置文件里一条非法条目丢掉全部设置」的报告时，把手势名单改用同一套逐项清洗并补两条断言（非法元素单独丢弃、合法兄弟保留）。

- **手势页排除名单没有「外部改文件后重建设置页」的路径**（2026-11-23，切换器排除名单实现时对照发现，**延后**）。新名单沿用了剪贴板名单的规则 `rebuilds_settings_for_list_change`（Settings 自己的编辑自己排队重建，Reload/Restore/Menu 由 apply 排队），但手势名单仍只走 `flags.gestures` 的就地控件刷新——列表行是从配置布局出来的，就地刷新不会重画它们。**重新审视的触发条件：** 下一次改动手势页的名单或 `flags.gestures` 的 apply 分支时，把手势名单纳入同一条重建规则，并断言「Reload 改动手势名单后页面重画」。

- **被排除应用仍在做缩略图预热，且 AX 查询无法为它跳过**（2026-11-23，切换器排除名单实现，**延后**）。名单是显示策略：被排除应用的窗口不发布成卡片，但 `thumbnail/pregen.rs` 的 AX 观察与前台预热仍会为它抓帧（不显示，只浪费 CPU/内存）；同时采集器不能把被排除的 pid 从 AX 查询输入里摘掉——`native_fullscreen_cg_window_ids` 要读 AX 映射才能解出全屏状态，摘掉会连全屏转换证据一起摘掉。**为什么这次不改：** 收窄抓图需要把同一策略穿进 thumbnail 的多个入口（pregen/capture/summon），而跳过 AX 需要先找到独立于 AX 的全屏证据来源，两者都是独立工作，且当前只影响开销、不影响「不显示」的承诺。**重新审视的触发条件：** 收到「排除某应用后切换仍卡顿/内存偏高」的报告，或下一次改动 thumbnail 的预热入口 / 全屏转换判定时，把策略穿进预热并在有独立全屏证据后跳过被排除 pid 的 AX 查询。

- **Dock 悬停预览：自动隐藏 Dock 的“保持展开”已实现，但超过 16 个窗口仍只显示前 16 张**（Dock 预览实现轮延后，保持展开部分已于 2026-11-24 由 `dock_preview/reveal.rs` 交付）。保持展开不再靠周期注入合成鼠标事件：模块在 Dock 进程上装一个 listen-only 的 per-PID event tap，只监听 Dock 自己的 `mouseExited`，用 `CGEventPostToPid` 把一次 `mouseMoved` 送回 Dock 的屏幕边缘点；面板关闭时再补一个 `mouseExited` 让 Dock 照常隐藏。真实指针不移动、其他 app 收不到事件，Dock 也不会因为持续的合成移动而反复重跑 hover/放大。仅在用户开启 Dock 自动隐藏时启用；tap 无法创建（权限/系统拒绝）时退回原行为。
  **仍然延后：** 窗口超过 16 张时只显示前 16 张、没有滚动/分页入口（`--e2e-state` 的 `hidden_windows` 已公布数量，设置说明按实情写“最多 16 个，屏幕较小更少”）。另：macOS 没有顶部 Dock 可实测，上边缘只覆盖布局单测。
  **重新审视的触发条件：** 收到“某 App 超过 16 个窗口在预览里缺窗口”的反馈，或需求方确认截断呈现形式；顶部 Dock 只在新增实机环境时再验证。

- **Dock 预览“真实 Dock 入口”的 M2 场景已交付**（2026-11-25，tooltip 锚点轮后续）：`scripts/e2e/dock-preview.sh`（M2，焦点 + 实例替换；不抓屏）用真实指针走完 hover 真实 Dock 图标 → 预览面板 → 悬停截断标题 → 提示框 → 完整标题不弹（同一帧消失、超过 `TOOLTIP_DELAY` 仍不出现）→ 在图标上注入一次真实短点击（`press_dismissals` +1 证明按下路径收起了面板）→ 点击激活该图标 app，且点击前的帧已显示面板消失、前一个 app 仍在前台，点击后 `preview_opens` 计数不变（不重开）。面板与提示框都是浮动层 `NSPanel`，所以证据来自三处独立来源：`--e2e-state`（items 的 frame/title_rect、`tooltip_rect`、`press_dismissals`、`dock.items` 的图标坐标）、WindowServer 窗口列表（提示框窗口必须真的落在 app 报告的矩形上）、以及系统的前台 app。目标不写死：场景遍历 app 自己上报的 `dock.items`，挑出“中心与面板中心可区分的截断标题”“完整标题”和一个“不在前台”的点击目标（前台 app 的图标无法证明激活）；任何一个找不到时报 NOT RUN（失败优先）；一个面板都没开时先做正面对照（至少一个 Dock 图标的 app 有在屏窗口），对照成立就判失败（Dock 菜单开着也是这个样子）。实例身份绑定到本次 `dev-restart` 报告的 pid，恢复动作在重启前复核 pid+启动时间。
  **仍未覆盖：** 自动隐藏 Dock 的“保持展开”只看 `revealed` 为真（场景会先把 Dock 唤出）；提示框在窗口级“上方放得下时不得放下方”的优先级断言；以及横向滚动跟随的窗口级位置。
  **重新审视的触发条件：** 需要覆盖自动隐藏 Dock 的保持展开时，或下一次改动 `dock_preview` 的 observer/panel 入口判定时，把 must-stay-open 的断言并入本场景。

- **Dock 预览面板不显示“还有 N 个窗口”的可见提示（第 2 轮代码评审 MEDIUM，**延后**：UI 增强）**（2026-11-24，Dock 预览实现轮）。`--e2e-state` 的 `panel.hidden_windows` 已公布被省略的窗口数，设置说明也已改为“最多 16 个，屏幕较小时更少”，但面板本身没有“还有 N 个”的页脚/角标，也没有滚动或分页入口。
  **为什么延后：** 需要新的面板布局行（固定高度 + 语义文案 + 三语言 + 命中/命中排除），属于后续 UI 增量；当前已不再对用户作出“全部窗口”的绝对承诺，且截断数量可被状态断言读取。需求方尚未确认首版截断的呈现形式。
  **重新审视的触发条件：** 需求方要求“在面板里看到还有多少窗口/可以翻页”；或下一次改动 `dock_preview/panel.rs` 的布局时，把页脚作为独立小改动补上，并给 `--smoke-dock-preview` 增加 hidden-count 断言。

- **`USAGE_GD_TRACKPAD` 常量标错 HID 页：`(0x01, 0x05)` 是 GamePad，触控板应是 Digitizer 页 `(0x0D, 0x05)`**（2026-11-24，device lane 恢复重构的独立审查 R1/R2 两次提出，MEDIUM——既有分类问题，**延后**）。`src/mouse/ffi.rs` 的 `USAGE_GD_TRACKPAD` 用在 `enumerate_locked` 的 `ConformsTo` 过滤和插拔监听的匹配里：它会把声明 GD:5 的**游戏手柄**误收为指针设备，也会漏掉只声明 Digitizer TouchPad `(0x0D,0x05)` 的触控板（Apple `IOHIDUsageTables.h`：GD 页 0x05 = Game Pad；Touch Pad 在 Digitizer 页 0x0D 下）。本机内置触控板经 `(1,2) Mouse` 上报故能命中 `(1,2)` 分支，且目前根本不出现在 `IOHIDEventSystemClient` 的 service 视图里，所以该错误对当前机器无实际影响；有 BT 键盘排除兜底，手柄混入也不会破坏归属（senderID 精确匹配）。
  **为什么延后：** 修正常量会改变 `is_pointer`/`service_kept` 与插拔匹配的设备集合语义（新增 Digitizer 页匹配 = 新的匹配字典条目），需要真实触控板与手柄设备做对照验证，本机两样都没有可验证硬件；且它独立于本轮修的重建风暴，改动面应分开。
  **重新审视的触发条件：** 下一次改动 HID 匹配/过滤路径（`service_is_pointer`、`enumerate_locked` 的 matching dict、插拔监听的 matching）时，把 Trackpad 改到 Digitizer 页 `(0x0D, 0x05)` 并补两类设备的分类断言（声明 GD:5 的手柄应被排除、声明 0x0D:5 的触控板应被收录）；或收到「手柄被当成鼠标/某触控板不生效」的报告时。

- **pointer 恢复记录的批次数上限（`PRIOR_BATCH_CAP=16`）被淘汰的是"最老"而非"最不可恢复"（device lane 恢复重构 R16 提出，MEDIUM——容量机制的设计取舍，**延后**）。场景：16 个 prior 批次 + 当前 `saved` 同时持有 A、B 两台设备的记录（共享一个 services array），本轮只枚举到 A：A 的记录迁移/重写后，B 的记录仍占整个旧批次，`old.saved` 收尾时成为第 17 个批次，触发 `prior.remove(0)` 淘汰最老记录——可能永久失去某台缺席设备的恢复记录。**为什么这次不改：** 该淘汰与 A 是否写入无关——B 的记录必须保留在它们自己的 array 下（B 未枚举，无法验证其对象存活），批次计数在任何写入决策下都是 17；拒绝 A 的写入只是让活设备丢配置，并不能阻止淘汰。批次数本身被 16 代独立枚举约束，触发需要持续多代且代代有不可恢复债务，属极端病理；容量上限的本意就是把滞留限定为"最老一笔"，语义已符合设计。**重新审视的触发条件：** 下一次改动 `PointerState` 的所有权结构时，考虑把批次粒度从"枚举代"细化为"按缺席设备的 service 子集重建小 array"（`CFArrayCreate` 只持有幸存记录的服务对象），让共享批次的释放与淘汰更精细；或收到「重插设备后恢复失效」的报告时。

- **枚举 client 仲裁是"整份列表"决策：两侧各持独有在线设备时无法两全**（device lane 恢复重构，评审多轮提出，MEDIUM——认知上无法判定的尾部，**接受为设计限制**）。场景：复查确认 A+无 ID 的 B；仲裁时旧 client 只剩 B、候选返回 A+同型号 C——提交任何一份整份答案都丢一台设备（选旧丢 A/C，选新丢 B）。反向场景同构：旧 client 对 D 盲视（陈旧缓存，正是重建要治的病）时选旧会永久丢 D 并造成 miss-重试空转。**为什么不按设备合并：** 服务对象的所有权绑定各自 client 的 services array，混发布需要把两个 client 的 service 句柄并入一个 array 并证明句柄在其 client 释放后仍有效；且 id-less 同型号设备本来就无法区分新旧句柄是否同一台——合并在常见重枚举场景会发布重复设备（可见回归换不可见尾部）。**当前取舍：** 全窗口等待后，覆盖判定满足的候选优先（新鲜 client 无陈旧缓存，是手头最权威的单一答案）；仅当候选可证不完整（required 集合未覆盖或读到 null）才回退到旧 client 的当前答案。被换下的设备由 attribution-miss 愈合路径在其下次事件时做有界恢复——这正是评审建议的"无需用户输入的有界后续确认"。**重新审视的触发条件：** 收到「某台无 registry id 的设备在蓝牙重连后长期不生效」的报告时；或 IOKit 提供跨 client 可比的服务身份（如稳定的 service 级唯一 id）使歧义可判定时，把歧义项按句柄级收养处理。

- **device lane 两处时序正确性没有回归断言**（device lane 恢复重构，评审 LOW 提出并坚持，**延后**）。① `copy_services_settled` 的新建 client 轮询按单调时钟 deadline 等待——RunLoop 连续立即返回（handled source）不得提前耗尽窗口；② `restore_pointer_settings_on_quit` 持 registry 锁横跨快照与恢复——枚举提交必须等它完成才能换装 client。**为什么这次不补：** 两者都需要真实 runloop 投递 source 与跨线程同步点，本文件测试风格是纯函数断言，`lane_harness` 目前只支撑批次级 hold/finish 信号，不足以驱动"连续立即返回"或"提交与退出交错"的受控时序；两处逻辑均可静态复核（deadline 分支与锁范围都很小）。**重新审视的触发条件：** 下一次改动 `lane_harness`（加入可控时钟或注入 fake runloop source 的能力）时，为这两条补上回归断言；或下一次改动 `copy_services_settled`/`restore_pointer_settings_on_quit` 的实现时，至少人工复核这两处语义。

- **device lane 合批回归测试只覆盖"是否创建"判定，未覆盖整批行为**（device lane 恢复重构，评审 LOW 提出，**延后**）。`the_create_budget_shares_the_enumerations_own_predicate` 验证了 `enumeration_would_create` 的四臂（reuse/rebuild/null/distrusted），但若调用方将来漏查批次额度，或把 `client_distrusted` 的置位从 `run_batch` 顶部移回复查分支内，现有断言仍可能通过——无法捕获"强制复查 + 插拔 + 设置查询合批时创建两次 client"或"新 client 读失败后仍发布 Ready"这类整批回归。
  **为什么这次不补：** 整批序列断言需要可注入的枚举结果（让 `enumerate_locked`/`IOHIDEventSystemClientCreate`/`CopyServices` 的返回值可控），当前纯函数层做不到；`lane_harness` 只支撑批次级 hold/finish 信号，不足以驱动"第一次 create+读失败、第二次成功"的受控序列。
  **重新审视的触发条件：** 下一次扩展 `lane_harness` 或把枚举结果做成可注入（trait/seam）时，补一个合批测试：强制复查 + 插拔 + 设置查询进同一批，断言新 client 读失败后本批只创建一次、最终快照仍为 `Failed` 且保留上次列表。

- **Dock 预览两种布局（单行 / 列表）：真实事件路径仍缺 M 级证据**（2026-11-24，Dock 预览单行+列表轮，第 3 轮复审提出，**延后**：未跑覆盖）。M1 已覆盖纯几何、配置回退、绘制与命中同源（`layout::boxes_for`）、最小尺寸、溢出与滚动夹紧；`--smoke-dock-preview` 的列表/横向/阈值用例已按受控预算构造（短而宽的 room 给列表、高而窄的给横向行），但**本轮没有运行 M2**（需要用户授权 `--full`）。仍缺的三项都要真实输入或真实窗口：① 滚动后点击可见关闭槽必须派发 `Close` 且 `wid` 正确——目前只有纯函数级断言；② `CGEvent` 滚轮真实投递到非激活面板、且前台应用不变；③ 滚动后立即点击真实窗口，断言激活/关闭了**哪一个**窗口（合成 wid 会被身份校验拒绝，无法用于此项）。
  **为什么延后：** 未跑覆盖（不是产品缺陷）：M2 需要焦点授权与替换实例授权，本轮的授权范围内不能执行；写一个从未跑过的场景还会让 `--full` 因场景自身缺陷而不稳。
  **重新审视的触发条件：** 下一次改动 `dock_preview/` 的命中、滚动或关闭路径时必须补这三项并在 `--include-focus` 下运行；或发布前需要 M 级证据时。

- **Dock 预览列表：`apply_resize` 的重建路径缺整链路回归**（同上，第 3 轮复审新增发现的修复，**延后**：测试仪器）。关闭一扇窗口导致玻璃尺寸变化时，`apply_resize` 现在保留窗口集合、模式、滚动偏移（夹紧）、`close_pending`/`closing_since`/`last_probe`，并保留 bundle 供图标重建。这些行为只能通过真实 NSPanel 重建验证（`build`/`destroy` 都要真 AppKit），M1 无法覆盖；`--smoke-dock-preview` 也未加入“连关两扇窗口、第二扇在重建后仍拒绝点击”的用例。
  **为什么延后：** 需要真实面板生命周期，属 M2 覆盖。
  **重新审视的触发条件：** 下一次改动 `panel::apply_resize` 或 `relayout_content` 时，在 `--smoke-dock-preview` 里加该用例。

- **Dock 预览列表：关闭失败恢复与重建路径的整链路回归（第 4–6 轮复审后仍缺，**延后**：测试仪器）**。`apply_resize`（尺寸变化时的重建）与 `cancel_close_matching` / 超时恢复现在都通过 `set_item_close_visible` + `apply_hover` 单一规则决定关闭按钮可见性，并保留 `(pid, wid)` 的关闭阶段。能验证它的只有真实 NSPanel 的重建（`build`/`destroy` 都要真 AppKit）：连续关闭两扇窗口、第二扇在重建后仍拒绝点击、超时恢复后未悬停项不显示按钮。`--smoke-dock-preview` 目前没有这三条用例。
  **为什么延后：** 需要真实面板生命周期（M2）。
  **重新审视的触发条件：** 下一次改动 `panel::apply_resize`、`cancel_close_matching` 或 `apply_hover` 时，在 `--smoke-dock-preview` 里补上。

- **悬停 peek:取消后已入队的 raiser 任务无法撤回**(Dock 预览悬停 peek 实现轮,R1 HIGH 的后半;R2/R3/R4/R5/R6 连续五轮标为 UNRESOLVED;2026-11-25,**仍然延后,理由见下**)。peek 的抬起走既有的 `overlay::activate_and_raise`,它在非 other-desktop 分支里同步做一次精确窗口落定,随后把剩余工作交给 raiser 线程;raisr 的任务用 `raise_intent_current(generation)` 判断是否已作废,而 bump generation 的只有**下一次** raise。所以"peek 被 forget/restore,但之后没有新的 raise"的时间窗内,已经入队的激活/重试仍可能执行并把一个正在离开的窗口重新抬到前台。
  **为什么延后:** 要修得让 raiser 接受一个"可撤销的外部授权"(peek 代次),它牵动 `window_collector/raiser.rs` 的授权模型——那是切换器自己依赖的共享子系统,应与 dock 预览的改动分开评审;窗口本身很短(一次 AX 落定 + 两次 8/20ms 重试),且 `drain_peek_restores` 的 `peek::restore_step` 会在还原前复核前台归属(含焦点窗口),最坏结果是多一次短暂抬升,不会把用户拽走后不回。
  **重新审视的触发条件:** 收到"悬停后移开,窗口又跳上来一次"的报告时;或下一次改动 `window_collector/raiser.rs` 的 generation/授权语义时,把 peek 代次作为第二个失效来源接进去,并在 M2 场景里断言"移开后不再有新的 raise"。

- **悬停 peek:"前台暂时读不到"时不还原的语义缺 M 级证据**(Dock 预览悬停 peek 实现轮,R1 HIGH#5 的附带项,2026-11-25,**延后**)。`peek::restore_step` 在 `Frontmost::Unknown` 时选择**不**还原(理由写在函数注释里:漏还原最多让窗口多留一帧,错还原会把用户刚选的应用拽走且不可见)。这条选择没有自动化断言,因为它需要"前台读取失败"的受控注入,现有 E2E 能力做不到。
  **为什么延后:** 造这个状态要 mock `NSWorkspace.frontmostApplication`,属于新的测试缝,不在本次改动的范围内;纯函数层的 `watch_peek` 已覆盖 `Unknown → Keep`。
  **重新审视的触发条件:** 提供前台读取的注入缝时;或 M2 场景框架支持"某次前台读取返回失败"时,补一条断言。

- **悬停 peek:还原定时调度的采样点与退出路径收尾**(Dock 预览悬停 peek 实现轮,R6–R9 连续四轮提出,2026-11-25,**延后**)。`schedule_peek_restore_settle()` 现在按窗口的 1/(N+1) 步长采样并把最后一次投递放在 `deadline - 120ms`,但:**(a)** 当同步查询很快返回 `Unknown` 时,循环剩下的时间可能为零,最后一次投递会紧跟第四轮,约 500ms 才恢复可读的前台仍可能漏掉;**(b)** 应用退出路径(菜单 Quit / 登出)安排了这个异步回调之后不保证它执行完。
  **为什么延后:** 这是一条只在"停用 Dock 预览的同时恰好有还原待办、且前台在 480–600ms 才可读"这条窄带上成立的问题;正确做法是给还原队列引入按绝对 deadline 的最小堆 + 一个主线程 timer,而那套调度器与 (b) 的退出收尾是同一件事,应在一次"重做 dock_preview 定时器"的小改动里一起做。继续在同一个 50ms 轮询 + sleep 线程的结构上打补丁,只会持续产生这一类"差 50ms"的发现。
  **重新审视的触发条件:** 收到"关掉 Dock 预览后窗口还留在前台"的报告时;或下一次改动 `dock_preview` 的定时器结构时;或 M2 观察到还原在退出时丢失时。

- **悬停 peek:连续点击的暂停请求归属**(Dock 预览悬停 peek 实现轮,R8–R9 两轮提出,2026-11-25,**部分处理**)。已修:较早点击不能抢先提交(intent 比对);新点击会把旧暂停请求的所有权转移给自己。未完全解决:当第一次点击的结果被判过期、第二次点击校验又失败时,请求的回收路径依赖 `PARKED_RESTORES` 与 `hide_panel` 的先后顺序,缺少"旧结果被跳过 + 最新结果失败 + 指针离开"这条端到端断言。
  **为什么延后:** 这需要在 `dock_preview` 里注入一个可控的点击校验结果序列,现有的 `MainThreadSlot` + 静态队列结构不支持;补它等于给这块引入一个测试缝,而该缝的形态取决于上面那条调度重构。
  **重新审视的触发条件:** 为 dock 预览引入可注入的激活校验时(M2 场景框架本就要求 `--e2e-state` 暴露这些状态);或收到"连续快速点两张卡后窗口留在前台"的报告时。

- **Dock 预览 list_mode：设置页阈值控件冻结/解冻的自动化断言**（dock-list-mode 轮，R1 MEDIUM 的控件半边，2026-11-25，**延后**：测试仪器）。`update_dock_preview_controls_enabled` 通过 `msg_send` 读真实控件状态（主开关、list_mode 开关）再写回冻结，无头环境无法实例化这套控件；`MainThreadSlot` 之外的设置 UI 测试缝不存在。面板行为半边（翻开隐藏面板、重开进列表、翻回恢复）已由 `smoke_list_mode_switch` 覆盖（M2），冻结/解冻已人工视觉验证（弹窗变灰）。
  **为什么延后：** 需要真实设置窗口（M2）或一个新的控件测试缝；视觉验证已确认行为正确。
  **重新审视的触发条件：** 下一次改动 `update_dock_preview_controls_enabled` 或设置页冻结体系时；或 M2 场景框架支持读取控件 enabled 状态时，补一条自动化断言。

- **Dock 图标点击动作缺真实输入的 M2 覆盖**（2026-11-26，dock-icon-actions 第 3 轮前主动分诊，MEDIUM——**延后**：未跑覆盖/测试仪器）。M1 已覆盖配置迁移、点击动作优先级、提交锁、纯 hide 跳过窗口扫描、AX 读取失败/发现不完整不等于“0 个最小化窗口”等纯逻辑；`--e2e-state` 也已暴露工作线程结果。仍缺真实 Dock 输入链路：active tap 的 pre-delivery 顺序、普通左键恢复/hide/minimize、Command+右键 quit/force-quit，以及设置改变恰好落在按下与抬起之间时的原生菜单不被误吞。
  **为什么延后：** 这些场景需要真实 Dock、真实目标应用和受控 victim app；quit/force-quit 本身有破坏性，不能在未授权的 M1 中做。当前补齐的是最便宜的充分断言层，不是产品行为的替代证据。
  **重新审视的触发条件：** 下一次改动 `dock_preview/dock_click.rs`、Dock 点击工作线程或 `--e2e-state` 场景框架时；或用户授权 `--full`/专门 victim-app 场景时，补真实输入断言。

- **Dock 关闭 smoke 的在途收集上下文归属**（2026-11-26，dock-close-commit 第 3 轮 LOW，**延后**：测试仪器）。`smoke_close_empty_preserves_next_hover` 在 `tick()` 后读取 `COLLECT_CONTEXT`，但目前只断言它仍是同一个值，没有先证明本轮 `PENDING_OPEN` 确实被消费、也没有断言上下文代际等于该 pending 请求的代际；若受控收集没有启动而槽里恰有旧上下文，用例可能误通过。
  **为什么延后：** 这是 smoke 证据严谨性问题，不影响产品行为；第三轮审查已 PASS，且本轮的三轮审查预算已用完。最小补法是在 `tick()` 前保存 pending 请求的代际，`tick()` 后同时断言 pending 已消费且 `COLLECT_CONTEXT` 正是该代际。
  **重新审视的触发条件：** 下一次改动 `smoke_close_empty_preserves_next_hover`、Dock 预览收集启动路径或 close-empty teardown 时补上该断言。

- **单个全局气泡中「新 SHA 任务启动」与「尚未结束的设置反馈」的展示优先级**（2026-11-26，settings-toast-unify 第 3 轮 MEDIUM，**接受为设计限制**）。审查建议严格保留当前设置反馈，等它结束后再显示上一笔 SHA 结果，最后才显示新一笔 SHA 的进度。这个顺序在单气泡界面上会让用户刚启动的长任务最长约 4 秒没有任何确认，读起来像点击无效；当前实现选择在启动新任务时先显示上一笔已完成结果，再恢复新任务进度，因此可能提前结束正在显示的设置反馈。
  **为什么延后/接受：** 这不是遗漏，而是单条共享气泡无法同时满足「每个短时消息完整展示」和「新启动的长任务立即确认」的取舍；当前优先级偏向用户刚发起的持续性任务。已通过代码注释和状态机测试固定该语义。
  **重新审视的触发条件：** 如果引入多条并存 toast、通知中心式队列，或收到用户明确反馈「启动下一笔计算时设置确认看不清」，再重新设计排序；下一次重构 `ui::toast` 所有权时也应重新评估。


- **窗口采集提速：普通 Space 的 `0x1` 类型证据可能随过滤丢失**（switcher-collect-speed 轮，R2 LOW，2026-11-29，**延后**：诊断路径）。`query_space_membership` 用 `space_type_mask` 的 `0x20` 位修正全屏 Space，也用 `0x1` 位把原生类型未知的 Space 补成普通桌面。R2 已把带 `0x20` 的行并回 membership 请求（影响卡片准入），但带 `0x1` 的行没有：若某个原生类型为 Unknown 的 Space 唯一的普通证据来自一个非卡片窗口，全屏来源诊断会把起始桌面记成未知。把所有带 mask 的行都并回请求会让 membership 从 ~55 个 id 回到 ~2,400 个，等于取消本次优化；而 `0x1` 只影响来源诊断，不影响 `admits_space_scope` 的卡片准入。
  **为什么延后：** 修它需要在 `query_space_membership` 里复用逐 Space 枚举已经拿到的窗口列表，为原生类型未知的 Space 补普通证据；这是 space 拓扑推断的独立改动，不应塞进一次性能优化。当前 `0x20` 证据已完整保留。
  **重新审视的触发条件：** 收到「全屏 Space 的起始桌面判断错误」的报告时；或下一次改动 `query_space_membership` / `space_groups` 的 Space 类型推断时，补「唯一普通证据来自非卡片窗口」的断言。

- **窗口采集提速：首帧提前显示会提前固定默认切换目标**（switcher-collect-speed 轮，R5 MEDIUM，2026-11-29，**延后**）。试过把首召唤期限在“已有快照”时从 120ms 降到 40ms：热唤起从 ~150ms 降到 ~47ms，但当缓存里仍是同一应用的旧焦点窗口时，40ms 的首帧会用它固定默认目标，随后到达的刷新保留该目标；快速点按（<120ms 松键）也会先亮一下面板，而 120ms 期限下会直接提交不显示。两者都是用户可见的行为变化，故保留 120ms。
  **为什么延后：** 正确做法是把提前显示的首帧标记为“临时”，让刷新确认默认目标后才固定，并保留点按的 120ms 提交路径；这牵动首帧选择状态机与提交路径，应与本次“采集提速”分开设计，并需要 M2 场景断言“30ms 松键 + 90ms 刷新”这一时间窗。
  **重新审视的触发条件：** 用户再次要求降低首帧延迟时；或重做首帧选择/提交状态机时；或单轮采集稳定降到 ~100ms 以下、刷新会落在两个期限之间时。

- **窗口采集提速：首召唤定时器取消缺少连续召唤的 M2 断言**（switcher-collect-speed 轮，R6 LOW，2026-11-29，**延后**：测试仪器）。`schedule_first_summon_timeout` 现在先用 `cancelPreviousPerformRequestsWithTarget:` 撤销旧的 `handleFirstSummonTimeout:` 再排程，R6 的静态复审认可这在主线程调度下足够，无需召唤代次。但现有基础 E2E 只注入一次热键，无法捕获将来移除取消调用导致的回归。
  **为什么延后：** 需要 M2 场景覆盖“首次刷新先完成、旧期限前再次召唤”，并断言旧期限不会显示面板或提交目标；现有 `scripts/e2e/switch-basic.sh` 只驱动一次召唤。
  **重新审视的触发条件：** 下一次改动首召唤定时器或 `scripts/e2e/switch-basic.sh` 时，补“旧期限不得消费下一轮”的断言。

- **MRU 剪枝落地：应用关闭最后一扇窗口后，旧键保留到进程退出**（mru-prune-landing 轮，R3 MEDIUM，2026-11-29，**延后**）。新的裁剪只删除“本轮完整读到权威 AX 窗口列表”的进程的死键。一个应用关掉最后一扇窗口但仍运行时，它没有任何 CG 行，不会进入 AX 查询名单，因而永远不是 confirmed；它的 MRU 键会留到进程退出。窗口销毁事件目前只清缩略图、AX 缓存和窗口识别记录（`window_refresh` 的销毁处理），不清 MRU。若该应用之后新开的窗口复用了同一个 CGWindowID，初始化会沿用旧时间戳。改动前所有死键都会永久保留，所以这是剩余缺口而非新回归。
  **为什么延后：** 正确修法需要两件事：一是用“已确认归属”的销毁事件删除 MRU 键；二是给 MRU 加 tombstone/epoch，防止销毁之前启动、销毁之后才 apply 的那一轮把旧键写回（缩略图 scope pass 已有类似的 epoch 模型可复用）。这属于窗口销毁状态机的独立改动，不应塞进本次“让裁剪落地”的修复。
  **重新审视的触发条件：** 下一次改动 `window_refresh` 的窗口销毁处理或 MRU 合并路径时；或收到“关掉某应用最后一扇窗口后重新开窗，顺序不对”的报告时。

- **注入型指针的滚动方向只补偿有证据的来源（RustDesk）**（rustdesk-scroll-direction 轮，R2 MEDIUM——**接受为设计限制**）。`compensate_injected` 只对「来源约定已知」且「系统确实翻转物理滚轮」两者同时成立时生效：`injector_forwards_raw_delta()` 由注入进程 worker 在非 HID 线程解析 bundle id / 名称后发布（RustDesk 命中 `com.carriez.rustdesk` 或名称含 rustdesk），未知来源保留修正前的行为。除 RustDesk 之外的软件 KVM 若也原样转发方向，用户仍会看到修正前的（方向相反的）反转语义。
  **为什么这样处理：** 注入事件上没有字段能说明发送端是否已按本机偏好预翻转，也不能从事件本身推断其约定；对未知来源一律翻转会改变目前正常工作的配置。把识别范围限定在有实测证据的来源，是唯一不会引入回归的做法。
  **重新审视的触发条件：** 收到其它软件 KVM（Deskflow、Synergy、Barrier 等）注入滚轮方向错误的报告时：在 `rustdesk_identity` 旁边补一条身份判定并加单测，同时补一条「未知来源不补偿」的回归断言；若将来事件携带来源约定字段，则改为读取该字段而不是靠进程身份。


- **零模糊开发对照会被 owned-blur 层数断言误报**（clear-hud 轮，R2 LOW，2026-12-01，**延后**：诊断路径）。`--glass-blur=0` 是合法的 no-blur 对照，`apply_blur_underlay` 会有意移除命名层；但剪贴板冒烟和 HUD 的 Backdrop 检查目前固定期望一层，因此强制 `--panel-material=backdrop --glass-blur=0` 这类开发对照会被误判。
  **为什么延后：** 这只影响显式开发对照，不影响任何 shipped 材质路径；正确修法是让每条断言读取该材质实际生效的半径，零半径期望零层、正半径期望一层。它不是本轮功能路径的准入证据。
  **重新审视的触发条件：** 下一次改动 owned-blur 开发对照、`--glass-blur` 语义或这两处冒烟时，按实际生效半径分层断言。

- **Dock 预览点击提交：smoke 未在抬窗边界断言精确的 pid/wid**（dock-preview-click 轮，R1 MEDIUM，2026-12-08，**延后**：测试仪器）。`smoke_click_commit_follows_panel_generation` 把合成 wid=900_001 的校验成功结果送进生产 `drain_activate_results`，提交路径会调用真实的 `overlay::activate_and_raise`（对不存在的窗口静默失败）。用例断言的是提交标记、restore 队列和面板关闭，删掉抬窗调用也能通过。在抬窗边界捕获并断言精确 pid/wid 需要给生产抬窗路径加注入钩子——这正是评审预算警告的"为测试仪器泛化协议"的尾部工作。
  **为什么延后：** 提交决策本身（代次匹配、行存在、非关闭中）已由该用例断言；抬窗路径本身是 `overlay::activate_and_raise`，被切换器卡片共用且有其自有覆盖。用户级"点击后焦点真的落在所选窗口"属于获授权 M2 的真实窗口场景，不是合成 smoke 的职责。
  **重新审视的触发条件：** 下一次改动 `overlay::activate_and_raise` 的调用契约或 dock-preview 点击提交路径时；或为 M2 e2e（scripts/e2e/dock-preview.sh）补真实"扫邻居图标再点卡片"场景时。

- **Dock 预览点击提交：两次点击乱序结果的 drain 级断言矩阵**（dock-preview-click 轮，R1 MEDIUM，2026-12-08，**延后**：测试仪器）。评审建议交错投递两次点击的结果，验证"旧结果无法提交或取走恢复、最新失败只重排一次、最新成功后迟到结果无法重新排入"。转移语义本身已有 M1 单测（`a_newer_click_adopts_the_restores_an_older_click_parked`）直接覆盖 park/unpark 所有权；drain 级矩阵主要防的是分支顺序回归。
  **为什么延后：** 矩阵的每个用例都要构造"两次点击都暂停了 peek"的面板状态并精确控制结果到达顺序，投入与其防的回归（分支顺序被人为改错）不成比例；分支顺序本身由代码注释固定。
  **重新审视的触发条件：** 下一次改动 `drain_activate_results` 分支结构或 park/unpark 所有权规则时，补"新点击失败后迟到旧结果不得重排 restore"的 drain 级断言。

- **Dock 点击 `bounded_probe` 时序断言对调度噪声敏感**（dock-hover-retry 轮，pi 复审 LOW-5，2026-12-09，**延后**：测试仪器/diff 外既有问题）。该测试要求 bounded probe 接近 3ms 预算返回；一次并行编译负载下实测 16.97ms 而失败，单独重跑 0.01s 通过。失败是调度噪声导致的假失败，不表明本次 Dock hover 改动破坏了点击逻辑。
  **为什么延后：** 这是既有测试仪器的时序边界问题，和本次 hover 修复无关；直接放宽边界需要重新判断该断言还在防什么回归，不能为了让本轮变绿而随手改。
  **重新审视的触发条件：** 下一次改动 `dock_preview/dock_click.rs` 或 bounded probe 时，重新校准预算断言（例如区分工作线程完成时间与主线程调度噪声），并保留「迟到答案必须被丢弃」的行为断言。

- **Dock hover retry：缺 frames 时保留 edge 的接线缺回归断言**（dock-hover-retry 轮，pi 复审 LOW-A，2026-12-09，**延后**：测试仪器）。`handle_event` 现在在事件缺 list/screen frames 时保留旧 `DOCK_STATE.edge`；把 `_ => state.edge` 回退成 `_ => None` 目前不会使任何测试失败。该断言属于「再多钉一个 X」的测试严谨性，不影响本轮已修复的产品语义。
  **为什么延后：** 三轮代码审查预算已经用完；复审明确该 LOW 不阻塞 PASS。按预算规则，最廉价断言（源码结构断言或事件接线单测）留给下一次触碰该状态更新时补，而不是为测试仪器再开一轮审查。
  **重新审视的触发条件：** 下一次改动 `handle_event` 的 DockState 更新、`dock_edge_from_frames` 的使用或 TileHit 一致性规则时，补一条会在 `_ => None` 回退上失败的断言。

- **Dock hover retry：`screen_frame=None` 事件可能清掉点击抑制 latch 的已知边界**（dock-hover-retry 轮，pi 复审 LOW-B，2026-12-09，**延后**：罕见瞬态边界）。若某次签名变化事件恰好因 `display_containing` 瞬时失败携带 `screen_frame=None`，`TileHit::consistent_with` 会认为 latch 的几何前提失效并清除它；500ms press 窗口过后，同一 tile 的悬停可能重新打开刚被点击关闭的预览。复审核对后认为静息按压期间没有签名变化事件，因此该路径在正常使用中不可达。
  **为什么延后：** 这是 AX/display 瞬时失败与签名变化同时发生的边界；没有可控注入缝能稳定复现，且三轮代码审查预算已经用完。现在为它为 `DockState.screen` 设计保留/失效语义会扩大本轮改动面。
  **重新审视的触发条件：** 收到「点击 Dock 图标关闭预览后，未离开图标却又自动打开」的报告时；或下一次改动 `display_containing` 失败处理、`DockState.screen` 更新或点击抑制 latch 时。

- **隐藏状态变化时卡片证据来源的 Unknown 标注**（hidden-state-crash 代码审查 round 1/3，2026-12-10，MEDIUM，**延后**：诊断字段 + M2 验证）。采集缓存缺少某 pid 的 hidden 记录时，卡片仍把 `app_hidden_source` 标成 `AppKit`；行为本身按“未知不过滤”fail-open，过滤决策没有错。可见徽标的实际重绘已在 round 3 修复：`state_refresh_changed` 按窗口身份比较并触发 `overlay::rebuild_cards`，`CardSignature` 也纳入了 `app_hidden`；但“徽标像素确实变了”仍需要打开切换器的 M2 隐藏/取消隐藏场景。
  **为什么延后：** 这是诊断字段和可见 UI 的 M2 断言缺口，不是崩溃、数据丢失或过滤错误；M2 需要用户授权，且 `app_hidden_source` 的最便宜充分断言要等 M2 真正消费该字段。
  **重新审视的触发条件：** 用户授权 M2 隐藏/取消隐藏场景时；或下一次改动 `window_refresh` 的 state_refresh 发布路径、`overlay/cards.rs` 的 hidden 徽标，或 `card_state_evidence` 的 `app_hidden_source` 时。

- **归档录制脚本仍把受 Git 跟踪的配置直接交给 `--config-file`**（font-native-typography 代码审查 round 1，LOW，**延后**：归档工具，非现行录制链路）。`docs/videos/promo/tools/v6/record_overlay.sh` 与 `docs/videos/promo/tools/v5/record_demo_scene.sh` 仍直接传 `docs/videos/promo/assets/*/config.toml`；本轮的默认值迁移会在启动时把样本里的 15/15/0.3/0.3 改写成 13/13/0.0/0.0 并写回，导致工作树出现意外差异，录制观感也和样本写明的字号不再一致。现行链路（`tools/promo-video/record_features.sh`、`record_keybindings.sh`）已在同一次改动里改为每次录制复制到临时文件，并把样本固定到新默认值。
  **为什么延后：** 这两个脚本是已发布视频（v5-demo、v6-overlay）的归档录制工具，不属于当前录制链路；改动它们要么改写归档样本的观感，要么给迁移加一个仅开发用的开关，两者都超出本次“只改浮窗默认值”的范围。
  **重新审视的触发条件：** 需要重录 v5-demo / v6-overlay 时；或下一次改动录制工具、或配置迁移机制（`migrate_card_text_style`）时。

- **`bt-power.py` 的 `--settle` 只有语义断言，没有时长断言**（bt-power-helper 代码审查 round 1/3，2026-12-12，MEDIUM，**延后**：测试仪器精度）。`scripts/bt-power.py` 的 `--settle` 与确认上限（`CONFIRM_TIMEOUT`）现在在帮助、头部注释和实现三处一致，"请求未被确认"也会以 exit 1 失败（`BT_POWER_STUB_IGNORE` + `BT_POWER_STUB_TIMEOUT` 用例覆盖）。未断言的是"确认之后确实等待了 N 秒"：真实的 `time.sleep` 需要一个可注入的时钟才能在 M1 离线断言，否则就是一条 flaky 的计时测试。
  **为什么延后：** 缺的是计时断言而不是行为本身；M1 里真实计时不可靠，而为此在“会关掉蓝牙”的工具上再加一个时钟注入开关，等于给打扰类工具多开一个可被误用的缝。
  **重新审视的触发条件：** 下一次改动 `scripts/bt-power.py` 的等待语义（`--settle`、`CONFIRM_TIMEOUT`）；或某个消费者要求 `--settle` 精确到秒时。

- **分组标题烟测的属性范围读取可能误报「混合属性」**（settings-type-native 代码审查 round 3，LOW，**延后**：测试仪器健壮性）。`section_headers_carry_the_secondary_role` 用 `attributesAtIndex:effectiveRange:` 并要求返回范围覆盖全文；Foundation 允许 `effectiveRange` 只返回连续同值范围的一部分，样式一致的标题也可能因此被判成混合属性而失败。建议改用 `longestEffectiveRange:inRange:` 并以全文为查询边界。
  **为什么延后：** 当前所有标题都由 `add_header` 以单一属性写入，实际构建路径不会触发；这是 M2 仪器在将来样式组合下的误报风险，不影响产品行为。
  **重新审视的触发条件：** 下一次改动分组标题的构建或该烟测，或 M2 报告「mixed attributes」但目视样式一致时。

- **分组标题烟测在前景色已提供时仍要求 textColor 可读**（settings-type-native 代码审查 round 3，LOW，**延后**：测试仪器健壮性）。即使属性字符串已带可用前景色，检查仍先要求控件 `textColor` 非空且可转 sRGB，否则失败；仅通过属性设置颜色的合法标题会被误拒。应先确定实际生效的颜色，再只转换该颜色。
  **为什么延后：** 生产路径显式设置 `textColor`，当前不会触发；属于烟测对未来写入方式的假设过窄。
  **重新审视的触发条件：** 下一次改动 `add_header` 的颜色写入或该烟测，或出现只以属性设置颜色的标题时。

- **e2e 的插拔断言只覆盖"回调送达"，不覆盖"lane 已完成重建"**（plug-monitor-lifecycle 代码审查 round 2，2026-12-13，MEDIUM，**延后**：测试仪器精度）。计数在 `device_change_callback_inner` 里递增，状态帧由 lane、监视器状态变更和 tap 启停发布，所以一帧能证明"回调到达 app"，不能证明"这次事件对应的重建已经处理完"。要证明后者需要在 lane 的批次结构里再加一个"已处理"计数并随批次发布。原故障（搬家后完全没有任何设备事件）用"送达"即可证伪，因此本轮不扩。
  **为什么延后：** 增加的是断言强度而不是产品行为；改动会动到 lane 的批次结构，而本轮已经改了线程生命周期与发布路径，再叠加难以验证。
  **重新审视的触发条件：** 下一次改动 `lane_loop`/`run_batch` 的批次结构时；或需要断言"重连后分设备配置已重新应用"时。

- **e2e 的插拔计数是全局的，没有绑定到具体设备**（plug-monitor-lifecycle 代码审查 round 2，2026-12-13，MEDIUM，**延后**）。回调里的 `sender` 目前没有解析成 VID:PID，要做就得在回调路径上读设备属性——那正是这条 PR 想避免的延迟来源。场景用"pid 与 seq 作用域内删除计数递增"排除误判：监听死了就一个删除都不会有。
  **为什么延后：** 会把属性读取放到投递路径上；最小充分断言已经能在原缺陷上失败。
  **重新审视的触发条件：** 下一次改动 `device_change_callback_inner` 或 `device_instance_tag`；或需要断言"某一台设备重连后配置恢复"时。

- **启动枚举与回调交错、快速拔插后的快照收敛没有场景覆盖**（plug-monitor-lifecycle 代码审查 round 2，2026-12-13，MEDIUM，**延后**：需要真机与毫秒级事件）。去抖（500ms）与延迟复查（700ms）有单测，但"启动枚举与回调交错"和"快速拔插后快照仍收敛到正确设备集"需要能稳定制造毫秒级插拔的手段，当前 e2e 做不到。
  **为什么延后：** 属于额外覆盖而非回归断言；现有 M2 场景只证明"重启后事件仍到达"。
  **重新审视的触发条件：** 有可编程的 HID 注入手段时；或下一次改动去抖/延迟复查逻辑时。

- **完整并行测试套件偶发两条剪贴板 keychain 测试失败**（plug-monitor-lifecycle 期间发现，2026-12-13，LOW，**延后**：既有 flake，成因未定）。`clipboard::model::tests::a_new_payload_replaces_the_old_one_and_reclaims_it` 与 `our_own_writeback_keeps_the_rich_payload_and_only_moves_the_entry` 在完整并行套件里偶发以 `the test session can store a payload`（`src/clipboard/model.rs`）失败。实测：单跑通过、`--test-threads=1` 通过、`cargo test --lib clipboard::` 通过、完整并行 3 次里失败 1 次；把当轮改动 stash 回 master 跑一次通过（样本只有 1 次）。判断是并行负载下的 keychain 时序问题，与本轮改动无关。
  **为什么延后：** 失败点不在本次改动范围，且成因需要单独调查（keychain 会话/ACL 与测试并行的时序），不属于这条 PR 的回归。
  **重新审视的触发条件：** 门禁因这两条测试再次变红时；或改动 `clipboard::model` 的测试会话/keychain 辅助时，补一条能稳定复现的用例（如串行化这两条或隔离其 keychain 会话）。

- **`finder-quick-actions.sh` 在本机整条失败，两种失败模式交替出现**（plug-monitor-lifecycle 收尾的 `--full` 全授权，2026-12-13，MEDIUM（门禁））。全量运行里报 `the window never reached its target frame`；把当前改动 stash 回 master 单跑同样报此行；再一次单跑则报 `could not establish a complete Finder baseline`。同一 HEAD 上两种模式交替，说明失败取决于 Finder 的 AX 窗口集状态，而不是被测代码。
  **为什么不在本轮修：** 场景依赖 Finder 的真实窗口/AX 状态与注入的全局热键，本机正被其它任务频繁使用（同 #98 的 `switcher-excluded-apps`：真实用户活动与场景争前台）；把失败归因到产品需要一台空闲机器。诊断时也确认过：热键经 `global_input` 送达且 app 无 action 记录，是因为场景自己会先写 config 绑定，手工复现少了这一步，不能据此判定产品。
  **重新审视的触发条件：** 有一台空闲机器可跑 `--full` 时；或下次改动 Finder 快捷操作（`finder_menu` / `small_window_frame`）或该场景的 baseline/wait 逻辑时。

- **`panel-edge.sh` 的 outline/shadow 检查前提已过时（liquid glass 不画应用描边且是半透明的）**（2026-12-13，**已修**）。`glass.rs::install_panel_outline` 对 `liquid-glass` 直接返回 `None`：系统玻璃自带方向性边缘，应用不再叠 1pt 描边（注释写明这是为了让面板"像玻璃而不是画出来的矩形"）；同时 liquid-glass 半透明，阴影载体本来就会让面板内部一起变暗（实测 0.910 vs 1.000）。旧场景在 liquid-glass 上跑这两项，"开关不生效"与"内部不该变化"都是**仪器假设错**，不是渲染缺陷。现在这两项改用 `opaque` 材质单独启动（临时 `--config-file`，跑完删除）并在状态里断言材质确实生效；texture/translucency 两项仍用真实配置。修复后 `panel-edge` exit 0：check 1 描边对比 16.8 vs 0.0 tone units，check 2 内部 0.0 变化。

- **两个 e2e 场景把 `launch_app` 当成"激活"，而驱动契约是后台启动**（2026-12-13，**已修**）。`switcher-excluded-apps.sh` 用 `cua launch_app` 之后等 `frontmost`，但 `launch_app` 明确不把目标带到前台，于是 phase 2/阶段 3 的"其他应用在前台"必然超时失败。改为在 `launch_app` 之后对确切 pid 调 `bring_to_front`（三处），场景 exit 0。

- **`tab-repeat.sh` 启动的 TextEdit 未退出，污染后续场景**（2026-12-13，**已修**）。它 `launch_app` 一个 TextEdit 当后台目标窗口但不清理，于是同一轮里的 `panel-action-keys.sh` 以 `TextEdit is already running; quit it first` 失败。现在只记录并退出**本次**启动的实例（启动前已在运行的 TextEdit 不动），`panel-action-keys` 恢复通过。

- **`finder-quick-actions.sh` 的最大化高度差 7pt —— 已归因为 Finder 的平台裁剪**（2026-12-13，MEDIUM（门禁），**已修**）。实测 `expected=(0.0, 33.0, 1470.0, 865.0)`，实际稳定 `(0.0, 33.0, 1470.0, 858.0)`：x/y/w 完全一致，只有高度少 7pt。受控实验（`NSScreen` 探针）给出屏幕 frame `1470x956`、visibleFrame `(0, 58, 1470, 865)`（菜单栏 33、Dock 58），**app 记录的目标等于 visibleFrame**，而 Finder 只应用 858——即 app 请求正确、Finder 在底部保留了 7pt。
  **修法：** 场景允许**高度方向**的这一个已测内缩（`_FINDER_MAXIMIZE_INSET_PT = 8`），x/y/宽仍按 2pt 容差严格比对，且高度不得大于目标；真实的最大化回归（少更多、或宽/位置偏移）仍然失败。
  **重新审视的触发条件：** 在 macOS 26 或另一台机器上跑该场景（若内缩不是 7pt，说明它是本机 Finder 的状态而非平台常量）；或下次改动最大化路径（`snap_accepts`、`set_frame_with`、`Zoom` 回退）时。

- **Finder 外置卷的验收状态只证明「扩展装了哪组目录」，不证明「Finder 为该卷请求了菜单」**（finder-external-volumes 代码审查 round 1，2026-12-14，MEDIUM，**延后**：测试仪器）。`--e2e-state` 的 `finder_menu_roots` 来自扩展自己回报的 applied set，它绑定到 host 实例与版本、且只在回报与已发布集合完全一致时记录，所以能证伪「扩展没装这个卷根」；但打开／保存面板拉起的另一个扩展实例也会应用同一集合，因此它不能证明是 `menuForMenuKind:` 为那个卷被调用过。要证明这一层，需要扩展在构建菜单时回报 trigger、目标卷与动作标识（例如新增一条轻量的诊断消息），再配一条 M2 场景用普通可见 DMG 覆盖挂载/卸载/开关/实际菜单动作。
  **为什么延后：** 加的是验收证据的强度，不是产品行为；它要新增一条诊断消息通道并写一个挂载真实 DMG 的 M2 场景，属评审预算警示的长尾，且 M2 需要用户授权。
  **重新审视的触发条件：** 用户授权 `--full` 并需要脚本化验收 Finder 菜单时；或下次改动 `menuForMenuKind:`/扩展心跳消息时。

- **未认证通道上的根目录版本可被伪造，挡住真实配置的恢复**（finder-external-volumes 代码审查 round 10，2026-12-14，MEDIUM，**延后**：需要认证 IPC，属独立设计）。分布式通知通道对本机任何进程开放，`State` 里的宿主编号与根目录版本都只是自报数值：一个进程可以借用活动宿主的实例串（在通道上可见）发一条版本极高的 `State`，扩展接受后就会拒绝真实宿主随后发回的较低版本，关闭外置卷开关也就无法生效。当前已做的缓解只覆盖**归属**（pid/bundle 校验、启动顺序、静默后让位、Quit 不永久退役），不覆盖**版本**：版本比较本身没有可信参照。真正的修法是把根目录同步移到带代码签名校验的 XPC 连接（或让扩展只信经由宿主签名的一条通道），这属于新的传输层设计，不是本轮范围。
  **为什么延后：** 修复需要替换传输层与身份模型；在没有认证通道前，任何版本启发式（如「重复 N 次后接受较低版本」）都只是提高成本，不能消除。产品行为在无攻击者时完全正常，已由 M1 与实机回报覆盖。
  **重新审视的触发条件：** 需要把 Finder 桥迁移到 XPC/Mach service 时；或决定给本机通道加签名校验时；或用户报告外置卷开关在运行中失效时（先确认是否可复现的非对抗场景）。

- **自动更新通知标记的回调测试拿不到真实的来源版本**（auto-update-notice 代码审查 round 3，2026-12-15，MEDIUM，**延后**：测试仪器）。`the_install_on_quit_callback_records_the_pending_update_notice` 走已注册的 `willInstallUpdateOnQuit` 选择器，但 `cargo test` 可执行文件没有 Info.plist，`bundle_info_string` 返回空串，删掉来源构建号或迁移来源版本的写入它仍可能通过。
  **为什么延后：** 是测试强度的长尾，不是产品行为；同一路径已用真实 dev 包做过端到端验证（N2 排程后写入 from/target，N3 启动打出 pending marker matched 并投递通知）。
  **重新审视的触发条件：** 下次改动 `update_notice` 的标记读写或 `on_will_install_update_on_quit`；或在测试里给 bundle-info 提供隔离的注入点时。

- **通知标记的回调测试未释放它 alloc/init 的 Objective-C 对象**（auto-update-notice 代码审查 round 3，2026-12-15，LOW，**延后**：仅限测试进程）。假 appcast item 与 delegate 由裸指针持有，假 `versionString` 返回的 NSString 也没释放。
  **为什么延后：** 泄漏只存在于测试进程，进程退出即回收，不影响产品。
  **重新审视的触发条件：** 下次改动这条测试的假对象时。

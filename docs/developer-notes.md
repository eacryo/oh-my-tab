# 开发环境说明

只影响源码开发和调试器启动的裸二进制的问题，不影响 Homebrew 安装或打包 `.app` 的用户。开发期间的常规启动方式是 `scripts/dev-restart.sh`；裸 `cargo run` 仅用于底层诊断。README 的开发环境说明指向本文。

## 浮动面板：面板/窗口矩形契约、描边与 elevation 阴影

三个浮动面板（切换浮窗、剪贴板 picker、剪贴板详情）现在画 1pt `card_border` 描边，并在 `high` 档挂 elevation
阴影。这件事有三处很容易被改坏，所以写在这里，而不是只写在代码里。

**两个矩形，各只有一个含义。** 面板的*窗口*比面板大：窗口会裁掉超出自身 frame 的绘制，而阴影需要在面板外侧有
空间，所以窗口 = 面板矩形按 `theme::elevation_insets(level)` 外扩。**面板矩形才是语义矩形**：布局、命中测试、
picker/detail 的组合几何、`PICKER_EDGE_MARGIN`、`clamp_into_visible`、切换浮窗的尺寸预算、按键 HUD 的已保存位置
以及 `--e2e-state` 的几何，全部指面板。只有 `setFrame:` 拿到外扩后的矩形。`glass::set_panel_frame` /
`animate_panel_frame` / `panel_frame_of` 是唯一的换算入口，面板的每次尺寸变化都必须走它们：直接用面板矩形
`setFrame:` 会把窗口缩小，窗口再通过固定的 autoresizing 边距把材质一起缩小——实测按键显示的键帽因此溢出背条 8pt，
因为它们是按面板尺寸排版的。对没有登记过外扩的窗口，`panel_frame_of` 原样返回窗口 frame，所以在从未安装过材质
底板的窗口上使用它是安全的。

**外扩量来自实测，不是算出来的。** `radius + |offset|` 只是图层阴影核心的边界，不是它衰减到零的位置：只按半径
外扩时，窗口最外一圈仍残留 8 个色阶的阴影。`theme::ELEVATION_SHADOW_TAIL_ALLOWANCE` 就是实测要求的余量；外扩量
同样要从放置预算和可见区收边里扣掉（外扩后的窗口一旦越界，AppKit 会*移动面板*——实测在菜单栏处推移 26pt——而不是
裁掉阴影）。复现该判定的命令是 `scripts/e2e/panel-edge.sh`。

**阴影需要载体，而载体不能裁剪。** `masksToBounds` 会裁掉图层自身的阴影，而三种材质都设了它（glass 那个是承重
的），所以阴影不能挂在材质层上。材质因此成为一个载体视图的子视图，阴影挂在载体的一个**裸 `CALayer` 子层**上，
绝不挂在视图的图层上：AppKit 会重置由视图管理的图层，实测 `addSubview:` 会把视图图层的 `shadowOpacity` 清零而
保留半径——阴影就那样静默地不渲染。`CALayer.shadowPath` 会在赋值时复制路径（Apple 头文件原文 "Upon assignment the path is copied"），而 Core
Animation 对图层上的 CF 类型属性按 CF 所有权持有（Apple QA1565），所以路径的创建、赋值、释放都在一处完成
（`ffi::layer_set_rounded_shadow_path`），图层保留自己的副本。同一图层上的颜色助手也因此不需要缓存。载体本身不能裁剪（`masksToBounds = false`）：
glass 的各个变体会把边缘画在 glass bounds 之外，因此按键显示的 smoke 现在直接断言*宿主不裁剪*，取代了原先按类
判断的代理（glass 本身或 `NSVisualEffectView`）——那个代理会否掉任何不裁剪的宿主（包括载体），而当初 bug 真正
关于的属性就是那个 mask。

载体的 `layout` 会按自身 bounds 重算阴影路径，这个钩子是刻意的：面板的尺寸变化是*动画式*的（picker 与详情开合、
切换浮窗在卡片关闭时重排），在每个 `setFrame:` 调用点设一次路径只能覆盖首尾两帧。

**描边是材质之上的一层装饰视图。** 三种材质共用一套实现：材质分支的结构不同（frost 带圆角 mask image，glass 会
裁剪自身），而 `swap_backdrop` 会迁移 `content_parent` 的子视图，装饰若放在那里就会被带进新层级、留下一条旧描边。
它重写了 `hitTest:` 返回 nil，因为它覆盖整个面板，否则会吞掉所有本该给面板内容的点击。

**开发开关。** `--panel-outline=off|after:N` 与 `--panel-shadow=off|med|high|after:N` 是给 M2（e2e）测量用的：每个都能
产出断言所需的对照帧，`after:N` 还能在同一次启动内产出（半透明材质跨启动不会渲染得完全一致，所以这一对必须来自
同一次启动）。`--panel-shadow=off` 会完全移除载体，因此它同时是模糊保留门禁的「无载体」基线。这些开关都不允许留在
运行中的实例上：`scripts/e2e/run-all.sh` 会连同 `--panel-backdrop`、`--clipboard-blank-text` 一起检查进程命令行。

## 开发模式下图标可能不正确

用 `cargo run` 跑裸二进制进行诊断时，浮层偶尔会把 oh-my-tab 自己的卡片显示成首字母占位块而不是应用图标，而且可能一直持续到手动清空图标缓存。图标缓存按 bundle id 索引，以可执行文件的 **mtime** 作为失效指纹；开发模式下每次构建都会重新链接二进制、改变 mtime，导致运行中实例的缓存条目失效。打包后的 `.app` 不受影响（安装后二进制 mtime 稳定）。正常开发运行请使用 `scripts/dev-restart.sh`；如果诊断用裸二进制出现此问题，可从菜单 *Clear Icon and Thumbnail Cache* 清空，或删除 `~/Library/Caches/oh-my-tab-icons/`。

## 调试器启动时鼠标控制可能失效

通过 RustRover 或其他调试器以 Debug 方式启动应用时，如果在启动阶段频繁操作鼠标，反向滚动和按设备配置等功能可能会失效。此时应用不再收到鼠标事件，滚动方向恢复为系统默认，指针加速设置也会停止生效，直到应用重启。目前主要在调试器启动的未签名开发构建中观察到这一问题，可能与 macOS 26 对调试器进程的 HID 层事件监听限制有关；打包的 `.app` 和从终端启动的二进制尚未出现相同行为。

## 全屏 Space 归属组

**自 2026-10-07 起，准入不再看这段来源关联**（见下一节的新契约）：切换器仍然只有在观察到同一窗口离开普通桌面、加入全屏 Space，并确认目标 Space 类型和显示器后才记录来源，但这条记录**只用于 e2e 诊断**（`space_contexts` 里显示这个全屏 Space 被算作哪个桌面）。应用启动时已经全屏、事件有缺口，或来源／显示器关系不唯一时，诊断显示「无从判断」——不影响任何窗口是否出现。Space 成员通知按顺序处理。归组正确时一次 Space 切换不会改变候选集合，因此 `--e2e-state` 在活跃 Space 上下文变化时额外写出 `refresh_context` 帧；断言只能读已应用候选集的帧（`refresh` / `refresh_context`），其他帧会把新上下文和旧的卡片列表配在一起。只有确知的事件丢失（队列溢出）才清除待确认转换证据；无法解析属主的成员事件只降低诊断连续性标记，因为一次全屏转换会为该应用的辅助窗口发出这类事件，按它们清空会把正在学习的转换本身清掉。配对窗口由 1 秒放宽到 3 秒：1325 加入事件可能早于 SkyLight 把新 Space 标成全屏，配对必须活到后续查询修正类型。旧版成员查询降级只接受明确处于屏幕上的窗口，不再把全屏尺寸当成跨 Space 放行条件。SkyLight 私有事件与查询接口属于尽力而为，未来 macOS 版本可能不再提供。

### 其他桌面的窗口

**2026-10-07 起的契约：准入只看「窗口在哪里」，不看「全屏 Space 来自哪个桌面」。** 当前 Space 的窗口、
以及**任意全屏 Space** 的窗口永远是候选（全屏窗口在别的 Space 上时没有 AX 元素，`kAXWindows` 按当前 Space
过滤，所以它的可达性不能依赖 macOS 从不暴露的「来源」关联）；另一个**普通**桌面的窗口由
`windows.show_other_desktops`（设置页写作「始终显示其他桌面的窗口」）放行，**当前处于全屏 Space 时也放行**
（此时显示所有桌面的窗口）。来源关联（学到或按原生顺序邻接推断）保留为诊断信息，不再参与准入——因此
「来源未知/推断错」不会让窗口消失，代价是有意的跨桌面串窗：开关关闭时其他桌面的全屏窗口也会出现。
被放行的跨 Space 窗口没有 AX 元素，因此以 CG 窗口名作标题、最小化状态不可读，也不会重新抓图。准入仍然遵守「AX 权威」。当某个应用的 `kAXWindows` 为空、而键/主窗口槽位仍然命名了它**某个**窗口时，
AX 已经对该应用的窗口集合作出答复：一个既不在该答复里、也从未被 AX 识别过的 CG 窗口是 AX 有意排除的
次级表面，必须拒绝——微信的 `3018` 主窗口旁有一个 280×380、离屏、同标题的窗口，从别的桌面看时它曾经
变成第二张死卡（没有 AX 元素，选中只会 `ax NO MATCH`）。该判定放在「其他归属组例外」之前，因为这类应用
正好落在 `ax_empty_pids` 里，否则会被例外先吃掉。一份很小的「AX 曾识别过的窗口」记忆（pid + 进程启动
时间 + CGWindowID；销毁时清除并带否决以防旧收集写回，进程结束时清除）保证真实存在的第二窗口在其桌面被
访问过之后仍可放行；自本进程启动以来从未访问过其桌面的真实窗口会先隐藏。键/主槽位也为空时，AX 对这个应用一个窗口都没命名，它没有可切换的
窗口可展示，其 CG 条目是面板，任何桌面上都拒绝。实测即 Stats：一个 280×800、layer 0、无父窗口、离屏的
菜单栏面板（标题「Combined modules」），对 AX 完全不应答（`kAXWindows` 为空，`AXFocusedWindow`/
`AXMainWindow` 均不支持）；它既会在自己桌面上成为一张死卡，也会在跨桌面时出现，选中没有任何反应。
三种状态必须分清：AX 命名了窗口（走「其他归属组例外」，仍受归属与形状门约束）、**AX 查询失败**
（`ax_failed_pids`，完全未知，保留 CG 兜底）、**AX 应答但未命名任何窗口**（拒绝）。若一个窗口元素都没回来、
而三个属性读里有一个失败，这算「查询失败」而不是「空答复」：窗口列表按 Space 过滤，那个窗口可能只有刚失败的
键/主槽位能拿到。查询失败时**只放行当前在屏的窗口**：没有 AX 答复就分不出真实窗口和已关闭的菜单栏面板，
兜底只覆盖用户看得见的东西（把 Stats 冻结让它的 AX 读超时，修复前会同时放行可见的设置窗口和已关闭的
「Combined modules」面板——正是用户报的那一对）。

准入要求成员
列表非空且命中的 Space 属于已接受的显示器拓扑：空列表或未受管的 Space 正是 orderOut／辅助表面的形状，
开关打开时同样拒绝。该开关不会放宽旧版降级路径——它区分不了「另一个桌面」和「离屏窗口」；最小化开关
仍然先生效，且生效的是下面这套补充后的状态：WindowServer 报为「在另一个桌面上最小化」的窗口也会被它过滤。

**其他桌面上的状态来自 WindowServer，而不是来自应用。** 另一桌面的窗口通常不在 `kAXWindows` 里（AppKit
用一个受 Space 限制的 WindowServer 查询构造该列表），所以 AX 答复描述不了它。每趟采集一次批量
`SLSWindowQueryWindows`，为这趟能叫出名字的每个窗口带回卡片所需的事实：`attributes` 的 `0x2` 位（在屏
/ordered-in）、`tags` 的第 60 位（最小化）与第 39 位（应用被隐藏）、`space_type_mask` 的 `0x20` 位
（窗口所在 Space 是全屏 Space）。解码优先级、逐字段证据来源与反例都在
`src/window_collector/window_state.rs`；每个呈现标志的来源与原始位由 `--e2e-state` 逐卡发布
（`minimized_source`、`fullscreen_source`、`ordered_in`、`ax_pairing`、`ws_*`）。这些位是未文档化的
WindowServer 字段。`--space-state-record` 让应用自建的 probe 窗口依次走 order-in、orderOut、最小化、
恢复、应用隐藏与取消隐藏并打印原始字段，`--smoke-space-state-matrix` 断言记录下来的矩阵（有未钉住的格
时它**失败**而不是通过）。本机实测（macOS 27.0.1 / 26A434，2026-10-07）：在屏时 `attributes` 的 `0x2`
位为 1；最小化会置 `tags` 第 60 位（`0x200100482001` → `0x1000200100480001`）并清 `0x2`；程序化的 `deminiaturize:` 会
把 `0x2` 置回，并在同一个 20ms 轮询样本里清掉第 60 位（没有任何样本出现「已回到屏幕但 tag 仍置位」）；
隐藏应用置 `tags` 第 39 位（`0x208100480001`）。同一次运行还给出两个事实：orderOut 的窗口**不是**最小化
（它的 tag 只掉了在屏位 13，即参考实现记录过的 #5714 判别），以及 `kAXWindows` 会漏掉 orderOut 的窗口、
但隐藏应用的窗口仍在列表里。全屏 Space 的 `0x20` 位后来在一扇真实的跨桌面窗口上验证：把它的 `AXFullScreen`
置为 true 后，行读到 `mask=0x20`、窗口位于新建的全屏 Space；退出全屏后回到 `0x1`。`--space-state-record`
自己产生不了这一格——本应用是菜单栏应用，AppKit 拒绝它的 `toggleFullScreen:`。

还有三条关于「窗口在别的桌面上」的本机实测事实，朴素模型都会搞错：
- 未最小化时它的 `attributes` 第 `0x2` 位**仍然置位**（该位描述的是窗口自己所在的 Space，不是「用户正看着的
  屏幕」）；在那边最小化会清 `0x2` 并置最小化位，恢复时 `0x2` 回来而 tag 已在同一个 20ms 样本里清掉。所以呈
  现状态不因哪个桌面是当前而改变。
- 一个所有窗口都在别的桌面上的应用，`kAXWindows` 什么都不列，但 `kAXFocusedWindow`／`kAXMainWindow` 仍会指
  向该窗口——这就是切换器准入它所用的 `RecoveredAx` 路径（跨桌面卡片能存在的原因）。AX 一个窗口都不回答的
  应用仍然被拒，见上文。
- 远程 token 枚举能拿到这种窗口的元素（实测：离屏 Chrome 窗口用了 43 个 id），动作路径将来需要超出 key/main
  时就走它。

跨桌面卡片的端到端断言——`minimized`／`fullscreen` 及其证据来源、`ordered_in`、`ax_pairing`、原始行字段——
都在 `scripts/e2e/space-desktops.sh`（M2 场景，用 `--include-focus` 跑）；场景现在从 `keyboard.modifier` 推导要注入的
组合键，而不是假定某一个。

最小化解码有意让 ordered-in 位压过最小化声明。参考实现实测的是**点 Dock** 的恢复：WindowServer 的 tag 会
在 AX 已经报「已恢复」之后再挂一段时间；本仓库自己的记录用的是程序化的 `deminiaturize:`，看到的是 `0x2` 与
「tag 已清」出现在同一个轮询样本里——它**没有**复现那个延迟，也不能代表 Dock 那条路径。两种情况下采用的规则
都是保守的那一条：只要 WindowServer 说窗口已回到屏幕，就不把它呈现为仍在最小化。当 ordered-in 字段读不到时，由 AX 读数单独决定，只有对
AX 完全不发布的窗口才看 WindowServer 的 tag。

缩略图：这类卡片**不会请求**新的抓图（本应用使用的抓图调用 `SLSHWCaptureWindowList`，以及针对越过显示器
的窗口所用的 `CGWindowListCreateImage`，都抓不到不在活跃桌面上的窗口；参考实现也不会去请求），但会显示缓存里已有的那一张——那是它还在自己桌面上时抓到的。生产端把它过滤掉，渲染端照旧读缓存；e2e（M2）快照为此发布
`thumbnail_ready`，让这个行为可断言。连缓存帧一起拒绝是错的：两个桌面都去过的用户，大多数卡片本来就有
一张，参考实现也是保留上一张缩略图。

激活：精确窗口的前台切换（`_SLPSSetFrontProcessWithOptions` + 窗口 id + userGenerated 模式 + 定向点击）
与应用激活（`NSRunningApplication activateWithOptions:`）都能移动 Space，谁先落地取决于状态。AltTab 对
跨 Space 目标依赖前台切换（「它同时会让 macOS 切到显示该窗口的 Space」），BetterCmdTab 把它保留为菜单栏
正确的跨 Space 兜底——他们放弃了 `CGSManagedDisplaySetCurrentSpace`，因为那个调用跳过 Space 切换机制，
从全屏 Space 出来时会让目标 Space 没有菜单栏。本项目现在**立即**发出精确窗口的前台切换与定向点击（不再先等窗口进入活跃桌面），AX 精确抬窗也随即提交；
窗口若尚未到达，AX 那一步只是落空，随后由**一次有界补做**重新抬窗（`OTHER_DESKTOP_LATE_SETTLE_BUDGET`）。
这个顺序是实测选的，但要注意这些数字是**抬窗工作线程内部的阶段耗时**（以工作线程开始为零点，不含此前的激活
调用与排队，也不是"五项成功条件首次成立"的时刻）：等待版本 3,227–3,288ms（最坏一次 4,613ms 且始终没有落地），
立即提交版本 139–291ms（同一台机器，2026-10-08，macOS 27.0.1／26A434；由 `scripts/e2e/space-desktops.sh
--include-focus` 的 `[raise] other-desktop terminal` 记录复现：`first_rescue_ms=0`、`first_ax_attempt_ms<=30`、
`elapsed_ms` 落在上述区间）。参考实现同样不等这个信号：AltTab 与 DockDoor 完全不等待，BetterCmdTab 只在它
自己的合成手势路径上等 Space 变化通知，vorssaint-utils 等的是 Space 可见性而不是窗口的 `kCGWindowIsOnscreen`。
本项目保留的判定信号仍是 CG 的 `kCGWindowIsOnscreen`（option 8）：成员关系查询在过渡期间滞后——实测中
CG 已经报告 `onscreen=true` **之后**紧接着做的成员查询，仍显示目标 Space 与当前 Space 不相交（两次读取是顺序
执行的，不是同一瞬间的两次采样）。`--raise-wait` 只用于对照旧行为，默认不启用。另外：终态里的系统前台判定目前不可用（那次读取属于主线程，通道尚未建立），所以实验开关下的终态在建立通道之前只会是 `unknown`，不会冒充 `landed`。这个文件早先的版本只依赖应用激活、跳过了前台切换；macOS 在某些
状态下会拒绝那个激活（`activateWithOptions=false`，目标始终没有成为前台——这正是用户日志里的情形），
于是这类卡片完全没有反应。此前这里写的「前台切换返回成功但活跃 Space 不动」来自一个没有辅助功能信任的
探针程序，是错的：该调用确实会切换，两个参考实现都依赖它。每次抬窗都会发布是哪条路径移动了 Space，
`scripts/e2e/space-desktops.sh` 还会用「抑制应用激活」的一趟单独验证兜底，而不是靠推断。

## 哪些进程会成为切换目标

**app 扩展**会发布普通窗口，但进程无法被激活，于是卡片永远打不开。收集器在任何辅助功能调用之前
就丢弃扩展进程（`app_identity::is_extension_process`），因为窗口本身没有任何线索。

在 macOS 26 上、系统设置对应面板打开时实测。下面的命令列出 WindowServer 报告的全部窗口，再打印其中
属于扩展的那些及其 layer、alpha 与 bounds；样例里的 pid 是那一次会话的，不属于本文档：

```sh
swift - <<'EOF'
import AppKit
import CoreGraphics
let all = CGWindowListCopyWindowInfo([.optionAll, .excludeDesktopElements], kCGNullWindowID) as! [[String: Any]]
for w in all {
  let pid = w[kCGWindowOwnerPID as String] as? Int ?? -1
  guard let app = NSRunningApplication(processIdentifier: pid_t(pid)),
        (app.executableURL?.path ?? "").contains(".appex") else { continue }
  print("pid=\(pid) layer=\(w[kCGWindowLayer as String] ?? "?") alpha=\(w[kCGWindowAlpha as String] ?? "?") bounds=\(w[kCGWindowBounds as String] ?? "?")")
}
EOF
```

```
pid=6622 layer=0 alpha=1 bounds={740x923 at 577,93}   DisplaysExt.appex，6 个窗口
pid=6629 layer=0 alpha=1 bounds={740x923 at 577,93}   LockScreen.appex，1 个窗口
pid=12862 layer=0 alpha=1                             VPN.appex，2 个窗口
```

所有窗口规则都会放行它们：层级是普通层，表面不透明、尺寸正常。失败发生在上一层，也就是进程：

```
[raise] SLPS failed: _SLPSSetFrontProcessWithOptions pid=6629 status=-606   (procNotFound)
[raise] activate fallback failed: pid=6629 activateWithOptions=false
[raise] fast recovery exhausted: activate=false slps=false click=true attempts=2
```

同一张卡片上 `AXRaise` 却返回 `first_err=0`，这正是陷阱所在：辅助功能接受了请求，窗口依然没有
上前，所以「raise 报告成功」不能当作「用户可以切过去」的证据。

因此判据落在可执行文件的位置 `.appex/Contents/MacOS/`，既不依据窗口，也不依据
`activationPolicy`。`prohibited` 看起来是自然的选择，但它是错的：同一台机器上有 12 个拥有窗口的
进程报这个值，其中包括 `/Library/Input Methods/DoubaoIme.app` 下的豆包输入法，而输入法是合法的
切换目标。路径判据不需要维护名单，就能把扩展区分开。用下面的命令可自行复核这个数量；
`prohibited` 即 `NSApplicationActivationPolicyProhibited`，它是某一次会话的样本，不是常量：

```sh
swift - <<'EOF'
import AppKit
import CoreGraphics
let all = CGWindowListCopyWindowInfo([.optionAll, .excludeDesktopElements], kCGNullWindowID) as! [[String: Any]]
var owners = Set<pid_t>()
for w in all { owners.insert(pid_t(w[kCGWindowOwnerPID as String] as? Int ?? -1)) }
var byPolicy: [String: Int] = [:]
for pid in owners {
  guard let app = NSRunningApplication(processIdentifier: pid) else { continue }
  let policy: String
  switch app.activationPolicy {
  case .regular: policy = "regular"
  case .accessory: policy = "accessory"
  case .prohibited: policy = "prohibited"
  @unknown default: policy = "unknown"
  }
  byPolicy[policy, default: 0] += 1
  if policy == "prohibited" { print("prohibited", pid, app.executableURL?.path ?? "?") }
}
print(byPolicy)
EOF
```

三个参考实现都漏掉了这一类，理由各自值得记下：BetterCmdTab 丢弃
`layer >= 20 || layer < 0`，alt-tab-macos 丢弃 *phantom* 窗口（已 ordered out 或 `alpha == 0`），
DockDoor 用 `layer == 0` 加一条 bundle id 黑名单。三者都保留了扩展的窗口，因为三条规则描述的都是
窗口，而窗口本身是正常的。

### 从切换浮窗里排除的应用

`[windows] excluded_apps` 是一串 bundle id，其窗口永远不会成为卡片。与剪贴板那份名单不同，它是
**显示**过滤：条目去掉首尾空白后按大小写不敏感比较；解析不出 bundle id 的进程永远不被排除
（fail-open——把认不出来的应用藏起来是更糟的失败）。匹配规则只有一条纯函数
（`window_collector::excluded_app_matches`），加载器的逐字段校验、设置页卡片和采集器共用它，三者对
"一个条目是什么意思"不会各说各话。

过滤点在**候选发布**处（`window_collector/collect.rs`），而不是把 pid 从 Accessibility 查询里摘掉：
`native_fullscreen_cg_window_ids` 要读 AX 映射才能解出全屏状态，摘掉 AX 输入会连全屏转换证据一起
摘掉，进出被排除的全屏应用时可能漏判。因此 CG 发布循环和 AX 回填循环都会拒绝被排除的 pid 并记下
`CardRejection::ExcludedApp`；定向（单应用）刷新对被排除的应用直接回空——否则浮窗开着时切进它，
卡片会立刻回来。缩略图预热仍然采集被排除的应用：这份名单是切换器的显示策略，不是抓图策略。

名单变化是一次候选策略变更，与 `windows.show_other_desktops` 完全同类：作废已提交的候选、让在途结果
失效、并关掉浮窗，否则一次很慢的首次召唤会回落到旧快照（快速松键还可能提交已排除的窗口）。在"主
候选枚举成功完成"的全量结果到达之前，定向结果只能更新观测数据；枚举失败会被有限次重试（三次），而
不是被当成"什么都没有". 设置卡片最多列 16 条，其余用 "+N" 说明需在配置文件中编辑——与手势页的排除
卡片同一条上限、同一种溢出形态，两者共用同一份描述（`settings/page_view/excluded_apps.rs`）。


### 从程序坞预览里排除的应用

`[dock_preview] excluded_apps` 是同一形状的一串 bundle id，但只属于程序坞悬停预览：命中的应用
不再回答 Dock 图标悬停，而它在应用切换浮窗里的可见性不变。过滤是**叠加**的——采集程序坞预览时把
`windows.excluded_apps` 与这份 Dock 名单合成一份定向策略，因为切换器名单本来就是窗口展示拒绝；反向
不成立，Dock 名单不影响切换器。

这份名单只改变下一次采集的准入，所以编辑后没有切换器候选枚举需要作废；但一个已经打开的面板可能正显示
新被排除的应用，在途采集也可能还带着编辑前策略返回。因此运行期会按策略变更路径关掉面板并推进
预览请求代次，使在途结果不能落盘成界面。由于 Dock 策略同时包含 `windows.excluded_apps`，编辑切换器
名单除了作废切换器自己的候选，也会走同一条 Dock 面板失效路径。设置页复用同一个共享排除卡片
（`settings/page_view/excluded_apps.rs`），只换 Dock 自己的文案、action id 与稳定行 identity。

## 缩略图卡片尺寸

浮窗的缩略图网格给**所有**卡片一个高度。用户可以用 App Switcher 页的「**缩略图大小**」下拉钉住它
（`layout.thumbnail_size`：`auto` 或基准卡片的百分比）；`auto` 则在 `THUMB_SCALE_STEPS` 里取**第一个按数量
估算放得下**的档（`thumb_scale_for_panel` → `thumb_count_estimate_fits`）。钉住的档位直接跳过搜索，因此
面板只会换行与滚动，不会缩小卡片。

`auto` 的估算从构造上就只依赖数量：用窗口数量、面板预算和一张**按基准比例算出的参考卡**——不看序列、
不看各窗口比例、也不看整组宽度上限。基准比例集合里每张卡正好这么宽，所以任何放得下的一行至少容纳
`floor((max_inner + gap) / (reference_w + gap))` 张，于是 `ceil(count / per_row)` 是排布可能产生的行数的
**上界**——而 `overflowed` 正是 `rows > max_rows`。因此通过判定的档位在基准比例集合下必然不溢出；远宽于
基准比例的集合不在该上界内，可能多出一行并在选定尺寸下滚动，这正是「自动档不受窗口形状影响」的代价。
钉住百分比只固定**大小**——`thumb_widths_with_max_card_w` 仍按各窗口自身比例算宽度并重新排布，因此换行
仍随窗口的数量、比例与顺序变化。

三件事仍使自动档位是窗口集合的粗粒度函数：

- 行数预算 `thumb_max_rows` 由卡片高度与可用面板高度算出，因此随档位变化：卡片越高，可放的行越少。
- 每行能放几张是卡片宽度的阶跃函数，而宽度跟随各窗口的宽高比；跨过「每行多放一张」的门槛会改变整组的行数。
- 整组的宽度上限来自 `thumbnail_max_card_width`：被判定为最大化的窗口（宽 ≥ 屏宽 90% 且高 ≥ 可用高 80%）
  里最宽的那个，决定所有卡片的宽度上限。

排布本身仍然依赖卡片的**顺序**——`pack_rows` 保留 MRU 顺序、再最小化剩余宽度，因此同一组宽高比在不同
顺序下可能一个需要三行、另一个需要四行——这正是 `auto` 不再用真实排布选档的原因。钉住百分比时，顺序只
决定卡片落在哪些行，不影响它们的大小。

实测 2026-10-07（复现命令：`grep "layout mode=thumbnail" ~/Library/Logs/oh-my-tab/oh-my-tab.log`）：
多一个窗口把选中档位从 1.10 移到 0.85、卡片高度从 248 移到 201——因为 1.10 到 0.90 都需要四行，而高度
预算只允许三行，只有 0.85 窄到能每行放五张。同一天、同一批 11 个窗口：从最大化窗口呼出选中 1.10
（248pt），从非最大化窗口呼出选中 1.00（230pt）——1.10 档下同一组宽高比在一种 MRU 顺序里排成三行、
在另一种里排成四行。记录在案的取舍是「优先不滚动，而不是优先尺寸稳定」；另一种
做法——先接受最多一行 teaser 溢出再降档，并且不再让宽度上限跟随单个最大化窗口——登记在
`docs/review-backlog.md`。

## 缩略图抓图：在屏窗口与越过屏幕边缘的窗口

抓图有两个入口，用哪一个由窗口本身决定：

- 常规情况走私有 `SLSHWCaptureWindowList`（`thumbnail/capture.rs`），它会把窗口裁剪到它所在的那块显示器内。
- 窗口有一部分落在所有显示器之外时走 `CGWindowListCreateImage`：它的 `CGRectNull` 边界表示「按窗口自身的
  外接矩形」，因此屏幕外的那部分也会留在帧里。

判定用窗口的 public CG bounds 与**显示器矩形并集**比较（`window_extent` → `rect_covered_by_rects`）：横跨两块
相邻显示器的窗口仍算完整在屏；落在两块显示器外接矩形之内、却处在两者之间空隙里的窗口不算；菜单栏与 Dock 的
预留区属于显示器（它们不会让窗口变成屏外）。窗口 bounds 或显示器集合读不到时走私有路径——「判断不了」永远
不会被当成「部分在屏外」。

2026-11-11 在 macOS 27.2.1 上实测：一个 1470x923 的窗口，底部 500pt 落在 1920x1080 显示器下方，用两种调用
分别抓图——`CGWindowListCreateImage(CGRectNull, kCGWindowListOptionIncludingWindow, wid,
kCGWindowImageBoundsIgnoreFraming)` 返回 2940x1846 px（完整窗口，屏外部分是真实内容），
`SLSHWCaptureWindowList` 返回 2940x846 px（只有可见部分）。逐个试过的 `CGSWindowCaptureOptions` 位
（bestResolution、nominal、fullSize、ignoreGlobalClipShape 及其组合）都返回裁剪后的尺寸，也就是说没有任何
flag 能让私有调用不裁剪。

`CGWindowListCreateImage` 在 macOS 14 废弃、macOS 15 obsoleted，且 macOS 15 发布说明写明使用这类抓图 API 的
应用「can trigger system alerts indicating they might be able to collect detailed information about the
user」。所以它只用于私有调用做不到的那一种情况，并且符号在运行时解析（`skylight.rs`）：未来某个 macOS 若
删掉这个符号，应用会退回被裁剪的私有路径，而不是启动失败。

来自完整窗口调用的帧也不会被直接当成「完整」：帧的宽高比会与窗口自身比较
（`capture_matches_window_aspect`，±25%），宽高比仍只匹配可见部分的帧会按「比例异常」计数（缩略图 metrics
行里的 `offscreen_aspect_anomaly`）并记日志。那只是裁剪的证据，不是「未命中即完整」的证明——等比裁剪不会
改变比例，抓图期间窗口改尺寸也会让完整帧看起来异常——所以这个计数只用于诊断，不决定帧是否入库。头文件还写明：窗口读不到时（例如 sharing type 为
`kCGWindowSharingNone`）会返回一张全透明的黑图；这种结果按无效处理，转而走私有调用。回归断言是 M2 runner
`offscreen_capture_smoke`：它自建一个窗口，在挂在最低显示器下方的那一半画一块洋红色标记，再经生产路径
`capture_window` 断言帧具有窗口的宽高比**且**仍包含那块标记——只断言尺寸的话，屏外部分被填黑的帧也会通过。

## 日志与内存诊断

默认日志路径为 `~/Library/Logs/oh-my-tab/oh-my-tab.log`。活动文件达到 10 MB 后依次滚动为 `oh-my-tab.log.1` 到 `oh-my-tab.log.5`。每次启动写入会话头——一行 `[logger]` 标记加一行 `[system]` 记录，含 `os=`、`os_build=`、`arch=`、`model=`、`locale=`——写入器每新建一个文件（轮转，或被删除后重建）都会在新文件开头再写一次，标记说明是三种情况中的哪一种（`session started`、`log rotated; the session continues`、`log file was recreated; the session continues`），因此重复的会话头不会被读成第二次启动。之所以重复，是因为导出的活跃文件可能从一次运行的中途开始，只有重复的会话头才能让真正被读到的那个文件带上机器上下文（复现命令：`grep -B1 -E '^[^[:space:]]+ INFO  \[system\] os=' ~/Library/Logs/oh-my-tab/oh-my-tab.log | tail -2`，取最新的一组会话头；该模式只匹配记录前缀，不会命中引用同样文字的 `[stderr]` 行）。轮转会在一个新的 `oh-my-tab.log.tmp.<pid>.<n>.staged` 名字下先把新文件和会话头完整写好，再用硬链接发布：硬链接只在活动名空闲时创建它，因此读者（包括导出的快照）要么看到没有活动文件，要么看到已完成的那一个，不会看到会话头还没写完的文件；若另一个进程在这段时间里占用了该名字，轮转按 fail-closed 失败停写，而不是覆盖对方的文件。`create_new` 保证暂存名是新的，崩溃残留或别人放在该名字上的符号链接既不会被跟随也不会被截断。轮转在移走旧日志之前，先通过把暂存文件硬链接到一个探针名来实测该卷；不能按硬链接发布的卷会在这一步停下，旧日志因此留在活动路径上、仍可导出，只是新记录停止写入，而不是退回“先暴露文件再写头”的发布方式。发布失败会删除暂存文件；崩溃留下的暂存文件或探针名由启动清理在超过 30 天后删除，且只匹配生成的名字形状，不会删掉用户放在同目录的近似名字文件。旧版按启动生成的日志和超过 30 天的旧备份会在启动时清理。

每条日志记录都带本地墙上时间的 ISO-8601 时间戳（含毫秒和 UTC 偏移），例如 `2026-10-09T10:37:23.286+08:00`，UTC 时区写作 `...Z`（复现命令 `tail -1 ~/Library/Logs/oh-my-tab/oh-my-tab.log`）。用本地时间是读自己日志的人预期的钟点，偏移则让不同时区的日志、以及同一文件里夏令时回拨那一小时出现两次的同一时刻，都能排到同一条时间线上。偏移取自 `tm_gmtoff`，因此与 UTC 相差非整小时的时区保留其分钟部分；偏移逐条记录而不是每次会话写一次，因为时区会在一次运行中改变（或被夏令时推动）。

启动约 60 秒后先记录一行，之后每 5 分钟记录一行 `[mem]`。日志包含当前功能画像、进程 footprint/RSS、采样期间 footprint 峰值、线程数，以及缩略图、剪贴板和窗口账本估算值。`footprint` 是 macOS physical footprint 指标，对应活动监视器的“内存”列，是判断内存压力的主要数字；`rss` 是当前驻留内存，会随 macOS 压缩或回收页面而下降。`footprint_peak_sampled` 是应用采样得到的峰值，`rss_peak_kernel` 是内核记录的进程生命周期峰值。

剪贴板账本会拆分文本、预览和元数据；磁盘缓存中的图片原图不计入驻留内存。日志不包含剪贴板内容和窗口画面。debug 日志只记录切换器按键 tap 中的 `Tab`、`Command`、`Option` 和召唤组合名，其余按键记为 `Other`，不包含键码和修饰位。

## 设备识别细节

应用通过 Generic Desktop 页的 Pointer(1,1)、Mouse(1,2) 和 Trackpad(1,5) 用途判断鼠标或触控板。它使用公开 API `IOHIDServiceClientConformsTo` 检查完整的 `DeviceUsagePairs`，而不是只读取单个 `PrimaryUsage` 值。

有些鼠标会报告错误的主用途。例如 **ATK A9 SE**（Nearlink/星闪鼠标）的 `PrimaryUsage = 6(Keyboard)`，因此在系统设置中显示为键盘，但它的 `DeviceUsagePairs` 同时声明了 Mouse(1,2)。检查完整用途列表可以将其识别为鼠标；如果只看 `PrimaryUsage`，设备事件会落入“最近使用”的档位。

有些蓝牙键盘的 HID 描述符也会声明指针用途，例如 Kzzi-i75 声明了完整的 Mouse 集合。设备下拉框会进一步检查蓝牙 **GAP Appearance**（0x03C1 = 键盘），数据来自 bluetoothd 写入 NVRAM 的缓存，并通过蓝牙地址与 HID 服务匹配。macOS 蓝牙面板的图标也使用这项数据。不在缓存中的设备（如刚配对的设备）以及非蓝牙设备，会回退到纯 HID 判定。

设备连接或断开时，下拉框会刷新。插拔事件会经过防抖处理，延迟重查用于覆盖较短的 BLE 休眠和唤醒过程。

枚举本身既不在主线程、也不在 HID tap 的线程上执行。一个 worker 独占 IOHID client 和所有慢步骤——新建 client 调度到 lane 自己的 runloop（与 tap 的 runloop 彻底解耦，tap 停止或重启都不再影响枚举），settle 轮询用 CFRunLoopRunInMode 现场泵它推进异步匹配，恢复批次还要再睡两次 50ms，属性读取是 CF 调用，重连后还要重新应用指针设置——每批结束后发布一份不可变快照。tap 用事件的 sender id 在快照的 registry-id 映射里查设备，设置页读同一份快照，因此两者都不会等 IOKit；查不到时只提交一次恢复请求。由归属失败触发的恢复先重枚举已调度的 client——重建会重新进入新 client 的匹配竞态——连续未治愈的尝试（所有记录过的 missed sender 枚举后仍未全部归属）把冷却从 2 秒退避到 60 秒，并在阈值后以每四次尝试一次的节奏换取有界的重建；真实插拔仍然立即重建并重新应用。debug 日志里的批次行记录原因、是否重建、设备数与映射数、以及累计 miss 次数（见 `src/mouse/device.rs`）。

## 剪贴板记录控制（暂停、排除的应用）

两条控制挡在所有写入路径之前：

- **暂停**（`clipboard.paused`，落盘）停止新增条目，但不关闭功能。实际生效的是 `src/clipboard.rs` 里的
  运行期闸门（`CollectionGate`），不是配置字段本身；闸门有三态：`Active`、`Paused`、`Baselining`
  （恢复期间为建立基线而保持关闭）。暂停期间的轮询仍然推进 `LAST_CHANGE_COUNT`，所以暂停期间复制的内容
  事后不可能被补录；恢复时只把当前 changeCount 当基线、**不读**粘贴板内容，基线取不到就保持关闭，并让
  配置、菜单标题、设置开关、面板图标一起停留在「已暂停」。`paused` 优先于 `enabled`：暂停 → 关闭 → 再开启
  仍然不记录，同一次配置变更「既开启又解除暂停」也走同一条基线路径。普通启动与普通开启保留既有的
  「记录当前粘贴板」行为。
- **排除的应用**（`clipboard.excluded_apps`，bundle id 列表）在轮询中**先于**载荷读取判定，因此被排除的
  复制不会被哈希、缓存、绘制，也不抽图标。两个信号取并集：最前台应用的 bundle id，以及粘贴板携带的
  `org.nspasteboard.source` 所声明的复制者（格式合法时）。该声明由写入方自报，因此**只能**作为额外信号，
  永远不能覆盖前台判定；空值、畸形值或超过 255 字节的值一律忽略，不能让它使前台判定失效。内置列表刻意
  很短（只收录有据可查的标识符）；字段存在之前写下的配置会获得它，用户显式清空则保持为空，后续版本**不会**
  把新默认项追加进已保存的列表。

`--e2e-state` 报告 `clipboard_privacy`（`paused`、`gate`、`excluded_count`、`excluded_apps`），场景可以直接断言
这些控制而不必从界面反推；`gate` 给出 `CollectionGate` 的三态，是「恢复期间仍不记录」的直接证据；「什么都没记录」的证据仍然是历史文件本身。

## 剪贴板历史落盘（加密、状态、迁移）

剪贴板功能开启期间，它落盘的每一个字节都是密封的：历史 TOML、图片原始字节、缩略图与详情图预览都走 `src/clipboard/crypto.rs` 的信封（AES-256-GCM；`magic | kind | key_id | object_id | nonce | ct+tag`，AAD 绑定 magic、kind、key_id、object_id）。信封里的内容格式不变，所以 TOML 结构与 `HISTORY_VERSION` 仍然描述历史本身。读取方按它请求的逻辑名重算 `object_id`，并拒绝头部与之不一致的文件，因此两个完整的同类文件无法互换。

主密钥是登录钥匙串里的一个通用密码项（`com.eacryo.oh-my-tab.clipboard-history` / `master-key`，值 `key_id || key`），用 `SecItemAdd` 语义创建——**从不更新**，所以另一个构建渠道（`.dev` bundle）不会覆盖 release 的密钥。dev 与 release 刻意共用这一项，因为它们共用同一个历史文件；探针显示「身份与 bundle identifier 相同、Info.plist 不变」的重建之间静默可读，换 bundle identifier 会弹框。开发构建曾每次启动都重新签名（时间戳构建号写进 Info.plist）而**每次启动都弹、且「始终允许」不跨重启生效**：**2026-10-08 已定位并修复**——项的 ACL 按「创建该项的应用的签名身份」判定，而这一项是 ad-hoc 构建创建的；开发包改用 Developer ID 签名并一次性重置了该项，此后重建后的开发包 67ms 静默读完（实测）。完整规则与未验证边界见下方「钥匙串授权」。每个 `--smoke-*` 启动都已与钥匙串隔离；其余不需要钥匙串的开发运行再用 `--clip-no-keychain`。

`src/clipboard/storage.rs` 掌握本次会话的状态，所有写盘、清扫、删除入口都先问它：

- `Ready`：密钥可用、历史已加载；允许读、写与孤儿清扫。
- `Unavailable(reason)`：本次会话拿不到密钥（被拒、被取消、钥匙串被锁，或 `--clip-no-keychain`）。**功能不可用**：不记录、不写盘、不清扫、不删除（2026-10-08 用户决定，取代早先「内存模式」的半可用状态）；进入该状态时，本次会话早先记录的条目连同待写字节一起丢弃。设置页横幅与面板空状态给出同一句提示，并提供「授予钥匙串访问」（重新读取密钥，系统弹一次授权框）。
- `Blocked(reason)`：数据在但读不出来（`damaged`、`foreign-key`、`version`、`migration`）或清理未完成（`purge-pending`）：不写盘、不清扫、不删除，且绝不替换密钥。**动作按状态给**（2026-10-12）：只有 `Unavailable` 给「授予钥匙串访问」；`migration`/`damaged`/`foreign-key`/`version` 给「清除并重新开始」（走与关开关同一个清理事务），因为重读密钥只会得到同一个 `Blocked`；`purge-pending` 不给动作（启动与改配置时自动重试）。关于页那行按状态报告（`Blocked` 显示「历史不可读」/「清理未完成」且不给钥匙串按钮，`Uninitialized` 显示「尚未读取密钥」）。`migration`/`damaged` 的句子带「重启应用可再试一次」，`foreign-key`/`version` 不带。

值得守住的几条：只有「不存在加密数据」（或用户清理之后）才创建密钥；清扫只在加载成功后执行；失败路径只做隔离（改名），不做删除；密钥缺失而存在加密数据时，把整个存储集合改名隔离（`*.failed-<ts>`）再重新开始。

明文 → 密文的迁移可续做且原子提交：先转换每一个被引用的缓存文件（已密封的文件必须用当前密钥、按预期 kind 与 object id 认证通过才算已转换），再发布加密索引，最后才删除明文索引。任何文件转换失败都会阻止提交（`migration`），明文索引与所有原件原样保留，供下次重试。

删除是一个事务（`purge-pending`）：先写意图（历史文件旁边，失败则退回 `~/Library/Application Support/oh-my-tab/`——绝不用 `~/Library/Caches`，系统会清理它），再失效在飞任务，然后删除并逐项验证，最后撤销意图。只有删除与撤销都确认成功才恢复写盘；陈旧标记会继续禁止写盘，从而不会删掉刚写入的新历史。待清理任务在启动时与每次配置变更时处理，且都早于任何加载或写入。删除范围包含应用自己命名的 `*.failed-<ts>[-n]` 副本与隔离标记 `clipboard-history.isolating`（副本按 `rename_aside` 的格式严格匹配、只认从当前路径推导出的兄弟项、不跟随符号链接）。事务结尾还有**完成边界**：在同一次 `SESSION` 加锁中推进代际并提交终态（`Done` ⇒ `Uninitialized`，否则 `Blocked(PurgePending)`），使执行期间捕获到代际的加载结果失效——否则一个「在清理推进代际之后、删除之前」捕获代际并读到旧字节的加载，会在事务结束后重新应用用户要求删除的记录。事务在**调用线程上同步执行**（关开关、`clear_on_quit`、「清除并重新开始」都是），所以点击时若正好有迁移或图片写入持锁，主线程会等它结束；2026-10-12 用户明确接受这一最坏情况（实测来自临时仪器，数字见任务评审归档），要改成后台执行的设计约束见 `docs/clipboard-encryption-plan.md` §4.7。

测试与冒烟从不碰真实钥匙串，也不碰真实剪贴板：`cfg(test)` 与 `--smoke-*` 使用固定测试密钥并配合临时存储目录（每个 `--smoke-*` 启动都在 `run` 的最开头进入这个隔离会话，早于读取配置与存储），而且冒烟进程不安装粘贴板观察者、不建轮询定时器，因此什么都不会记录用户复制的内容——那种记录会用源码里公开的测试密钥加密，等于人人可读。`--clip-no-keychain` 强制走 `Unavailable`，让不可用分支保持可达。`--e2e-state` 报告 `clipboard_storage`（`state` / `reason` / `key_provider` / `plaintext_leftover` / `keychain_acl`）与 `clipboard_notice`（各表面**实际应用**的动作：`settings_banner` / `picker_empty_state` / `about_row` 取 `grant` / `clear` / `hidden` / `absent` / `unset`，加 `about_status`）——`state`/`reason` 说明状态机的决定，但分不清「按钮被隐藏」与「该表面根本不存在」，也分不清「状态该给的动作」与「界面实际给的动作」；断言「已加密」的场景仍必须自己读磁盘文件——应用自述不算证据。
两条运行观察。

**离线加载与耗时**：加载之所以放在主线程之外，是因为钥匙串读取可能阻塞（开发构建实测：读取本身约 11 秒，其余决策 0.2 秒；期间应用完全可用，这正是拆分的意义所在）；因此 `clipboard_storage.state` 在加载落地之前会读作 `uninitialized`，断言它的场景必须等待并触发一次新的快照。

**钥匙串授权**（已实测、推断与未验证必须分清）：**2026-10-08 定位并修复**。判定规则（三个 C 探针 + 实机）：**钥匙串项的 ACL 按「创建该项的那个应用的签名身份」判定**。自签名/ad-hoc 构建创建的项，二进制一变就不再被承认（探针：重建同一路径、重新签名后读取即弹框）——这是历史现象，已不再适用于本机（2026-10-08 一次性重置后，项由 Developer ID 身份创建，重建后实测 67ms 静默读完）。Developer ID 构建创建的项跨同样的重建仍被承认（探针：静默；实机：重建后的开发包无弹框）。**注意不要把 ACL 的文本形态当成稳定性判据**：macOS 用废弃读取 API 对非 Apple 锚定的应用一律报「路径」，`--e2e-state` 的 `keychain_acl`（`requirement` / `foreign-requirement` / `path` / `none` / `unknown`）只是形态报告。**应用无法认领别人的项**：用 Developer ID 签名去删异签名创建的项返回 `errSecInvalidOwnerEdit`（-25244，实测），所以历史遗留项只能由用户删掉一次、再由应用新建（旧存储集合按设计改名保留为 `*.failed-<ts>`）。**未验证**：正式构建（Developer ID）安装在没有重置过的旧环境时的行为——「最多弹一次后静默」是预期而非保证。每个 `--smoke-*` 启动都已隔离（测试密钥 + 临时目录），M1 冒烟既不读钥匙串也不会弹框；其余纯 UI 验证可用 `--clip-no-keychain` 完全绕开钥匙串。



## 全局按键绑定

窗口控制与快捷操作现在是同一个功能:一份有序绑定表、一个动作注册表、一个事件引擎、一个总开关。
`[key_bindings]` 保存 `enabled`,`[[key_bindings.items]]` 保存 `action` / `trigger` / `enabled`。

- **只有一个引擎。** `key_bindings::engine` 独占唯一的 session tap,并在一张不可变的
  `Arc<BindingTable>` 快照上解析按键。tap 从不读配置:一条绑定是否生效只在建表时决定
  (总开关 **且** 行开关),不存在第二处能让它继续生效或失效的地方。`Action::group` 只作为
  分类保留(决定选择器里的位置,以及是否作用于最前窗口),不再是闸门。新增一个动作 = 在
  `key_bindings::action` 加一个变体、一条 `ALL` 记录、一个配置 id、各语种一条文案键,
  以及一条 `execute` 分支;其它地方不再枚举动作。
- **按下配对。** 被吞下的按下按**物理主键**记到对应松开为止,所以「先松 Option 再松主键」
  仍然配对;从未被吞的 repeat/keyUp 一律放行而不是触发动作。我们自己合成的输入(鼠标按键映射、
  锁屏和弦、访达的 Cmd+N)都带 `SYNTHETIC_MARKER`,并在读写记录之前被滤掉——否则把锁屏和弦
  绑给动作会每次再锁一次。
- **保留和弦。** 切换器(`keyboard.modifier` + Tab,允许额外修饰位)与剪贴板快捷键各自占用
  自己的和弦,两者都从**生效后的配置**算出,不写死。冲突只有一处解决:`Config::settle_reserved_shortcuts`,
  加载时(逐字段回退之后)与运行时(任何发布之前)都跑同一套——剪贴板先让位(它可以改绑,切换器不能),
  然后绑定对最终保留集让位;剪贴板已经在默认值上且仍冲突时,让位的是绑定。**定型后的配置**才用于
  持久化、缓存(`event_monitor` 的和弦)、界面与发布,所以不存在"之后又用未协调的 `new` 发布"的路径。
  两个设置界面都拒绝制造这类配对;没有 Command/Option/Control 的和弦一律拒绝:绑定是全系统吞键。
- **录制与添加流程。** 录制期间引擎保持挂起,直到捕获到的和弦**真正释放**(`RecStage::WaitingRelease`;
  捕获键的 repeat 与松开都被吞掉,判定是纯函数 `release_wait_step`);`RECORDING` 置位时引擎一律放行。
  录到的和弦先成为添加行的**草稿**,确认后才写入;取消录制、关窗、权限撤销或切页都会清掉它。
- **执行规则**只在 `key_bindings::execute` 这一处(主线程唯一入口):录制优先(录制期间不执行
  任何绑定);先取消进行中的切换器会话(否则松开切换器修饰键会把本次动作之前选中的卡片提交);
  窗口动作不作用于本应用自己的窗口(固定版式面板,判定不合格就 no-op,不会偷偷改操作后台窗口)。
  除此之外绑定一律生效,包括 oh-my-tab 自己在前台时。
- **单向迁移。** 旧的 `[window_control]` / `[quick_actions]` 仍然被读取并播种进绑定表(行开关
  取对应 flag,加载时绝不相与),但不再写回:第一次保存就会丢掉旧段,因此降级会失去绑定表。
  总开关由旧文件可能写过的一切**取或**得到——旧段的 `enabled`,以及过渡版写下的
  `key_bindings.window_control_enabled` / `quick_actions_enabled`——所以曾经开过任一分组的用户
  不会因此被关掉;文件自己写了 `key_bindings.enabled` 时以它为准。由于这两个开关现在共用同一个
  总开关,**关闭**过的分组在迁移时其行也播种为**关闭**:分组已关却把行留为开启,这些行会随着
  另一个分组撑起的总开关一起生效,重新武装用户已经关掉的拦截(窗口方向那几行会覆盖文本框里的
  Option+方向键)。开着的那一组保留行级 flag,所以关掉总开关再打开能精确恢复用户原来的那套绑定。
  过渡版配置**已经写有自己的 `items`** 时同样折叠:就地关闭该分组的行,保留原有顺序与触发键,
  因为那份列表是在两个开关还各自独立时写下的。文件自己写了 `key_bindings.enabled` 时,那是用户
  对合并后功能的决定,两种列表都不折叠。两组都关时行级 flag 原样保留——此时只是功能尚未启用。
  列表缺失时播种出厂条目;`items = []` 表示用户删光了绑定,予以尊重;某一条损坏只丢它自己,
  兄弟条目保留。
- **一页一开关。** 设置页只有一张卡片:总开关,然后是配置顺序里的每一条绑定(窗口控制与快捷
  操作不再分成两张卡片),底部还有一条承载整行「添加绑定」按钮的页脚带。关掉总开关是**冻结**这些
  行、页脚按钮与面板而不是隐藏,用户可以先看到装了什么再决定启用。右上角菜单只有一个「按键绑定」
  项对应总开关:一个菜单项只能表达一个状态,所以两个分组项无法合并进去。
- **每一行自带操作。** 绑定就在它自己那一行上编辑与删除:「编辑」打开预填该条绑定的面板,「删除」
  **不弹确认**直接删掉它(用户明确选择)。页面级选中已经不存在了——`＋/－` 分段控件与选中行的
  `selection_bg` 底色都已去掉——因为每行的按钮在按地址索引的注册表里带着自己要作用的下标。这张
  注册表保证的是**点击**:一次重建会注销全部旧地址、再登记新地址,按钮因此不可能作用到列表里已经
  不存在的绑定上。但它**不能**保证按下标去**写入**是安全的,因为点击不是列表变化的唯一途径:配置
  重载可以在面板打开期间删掉一条,而下标仍然解析得到、只是指向了另一条绑定——编辑 `[A, B, C]` 里的
  `B`,外部删掉 `B` 后重载成 `[A, C]`,按下确定就会覆盖 `C`。因此写入路径比对的是**身份**而不是
  位置:`EditTarget` 记录面板打开时那一条的动作与快捷键,`resolve_edit_target` 只有在该下标仍然是
  同一条绑定时才放行,否则以 `errors.key_binding_edit_stale` 拒绝。删除同样会重新读取配置长度。
  下标因此不再需要像旧的选中那样被失效处理,`key_bindings_selected` 固定输出 `null`——保留它只是
  因为 e2e（M2）快照的契约要求该字段存在；类型不作承诺，断言按 `null` 写。
- **编辑与新增共用一个面板。** 两种模式是同一个面板:`BINDING_EDITING` 保存正在编辑的下标,或用
  `None` 表示追加;它只决定确定时写入什么、以及各字段的初值。预填走纯函数
  (`picker_index_for`、`chord_text_for`),因此规则不用开窗口就能测。有两个细节要紧:正在编辑的
  那一条**要从它自己的重复检查里排除**(重新录制本行现有快捷键是最常见的编辑动作,拿这一行去和
  它自己比会把它拒掉);而下标已经不存在时,写入会用专门的消息拒绝,而不是覆盖搬到该位置的另一条
  绑定。
- **新增在面板里完成。** ＋ 打开一个浮动 `NSPanel`(沿用鼠标控制页映射面板建立的模式),里面是
  动作下拉、快捷键行与取消/确定;页面本身保持纯粹的一份列表。面板持有草稿直到按下确定,所以用户
  点头之前什么都不会写入。两条规则保证面板不撒谎:改动动作会丢弃为上一个动作录下的快捷键;确定
  前会重新读取下拉框,因此过期的草稿绝不会被当成另一个动作写入。离开该页会关闭面板并取消录制,
  关闭设置窗口同样如此。面板以 `alloc`/`init` 创建且 `setReleasedWhenClosed: false`,
  `close_binding_panel` 会**先**清空每个已保存的视图槽**再**释放它——面板会连带析构其 content
  view 的整棵子树,留着未清的槽就是悬垂指针。
- **e2e 状态。** `--e2e-state` 会输出 `key_bindings_entries`、`key_bindings_live` 和
  `key_bindings_enabled`,场景因此可以断言迁移结果,以及「总开关关闭时没有任何绑定生效」。它还会
  继续输出 `key_bindings_selected`,现在恒为 `null`,因为 e2e（M2）快照的契约只要求该字段存在,类型不作承诺。

## 切换浮窗的面板动作键（Cmd+W / M / H / Q）

这四个面板动作键各有一个开关，都在应用切换页（`windows.panel_close_enabled` / `_minimize_enabled` /
`_hide_enabled` / `_quit_enabled`），默认全关：退出应用是破坏性动作，隐藏应用也会改变用户眼前的画面。

- **路由。** 带 Command 的按键等价物不会走到 `keyDown:`，AppKit 会先交给 `performKeyEquivalent:`，
  所以浮窗在自己的窗口上覆盖它（`src/overlay/panel_keys.rs`）——与设置窗口处理自己的 Cmd+Q 是同一套
  机制。
- **决定是否吞键的是归属，不是结果。** 一旦 `panel_actions` 把某次按下记为已认领，即使动作已经无法
  执行（tap 放行之后、主线程回调之前浮窗已隐藏），处理函数仍然吞掉它。此处返回 false 会把已被面板
  认领的 Cmd+Q 交给本应用自己的「退出」菜单项、把 oh-my-tab 退掉——设计评审点名过的失败——所以这里
  只取消动作。
- **本次召唤变为粘滞。** 按下动作键后浮窗保持打开，之后再松开触发修饰键也不会提交卡片；用户用
  Return 或点击提交、用 Esc 关闭。其余每一条退出路径都会清掉粘滞状态，因此没有状态会活过本次召唤。
- **隐藏或退出会换掉最前应用**，让这个非激活面板失去 key；常规的 resign 路径会把它当成「用户点了
  别处」而关掉面板。一个有 750ms 时限、只能消费一次的守卫（`ACTION_FOCUS_WINDOW`）只压制该动作
  自己造成的那次 resign。
- **按键跟随当前布局。** 每个动作对应的物理键在主线程上按当前输入源解析（`keycode_for_character`），
  解析不到时按**每个动作各自**回退到 ANSI 位置，因此一个键解析失败不会连累另外三个。

## 设置页：描述、布局、渲染是三段

`settings/page_view/` 对 `PageInput`（`Config` + `ThemeInput` + 当前选中的鼠标设备）是纯的。三段按
顺序执行，永不合并：

1. `page_view(&PageInput) -> PageView` 为每一行产出一个 `RowSpec`——文案键、控件种类、显式的
   `ControlId::{Field, Action}`、初值、选项、依赖、分组，以及该行的搜索条目（作为值）。它不创建视图、
   不读配置、不写搜索索引。
2. `layout_rows(&PageView, &LayoutInput, &PageMetrics) -> PageLayout` 是唯一的布局计算。`LayoutInput`
   携带内容宽度、文档高度（`doc_top`，行按它落位）、可见页面视口、横幅最终父视图的矩形、
   `SettingsLayout` 与实测文字尺寸。
3. `render_page` 只应用这些框。

已迁移页面的控件身份由构建时产出的 `ControlTable` 识别，而不是手写指针比对：`PageRegistrations`
在替换旧条目之前校验整页，重复身份会中止构建，旧视图与旧映射**一起**保留。`bind_page_controls` 在
校验成功之后才填充分发、回填与冻结列表仍在读的 `SettingsUi` 字段。落位记录存的是**相对行原点**的偏移，
所以条件行收起或视口变化时控件跟着行走，而不是停在建页时的坐标。

同一份纯更新描述（`page_update_description`）同时供 `load_settings_from` 与就地刷新使用；
`ControlUpdate` 分别携带控件的值与显示文本，因为滑杆的档位不是它的读数（页脚字号）。

可复现整个页面描述的命令：`scripts/cargo-test.sh settings::page_view`。
## 设置备份（导出与导入）

「导出设置」把当前配置按普通 TOML 写出，前面带一小段注释头（`# oh-my-tab settings export`、
`# format = N`），所以文件正文本身也是一份合法的 `config.toml`。「导入设置」用应用**自己的加载器**
解析它，而不是直接反序列化，两个方向因此都能跨版本工作：本版本不认识的字段被忽略，认识但拒收的
字段按字段回退，旧文件里的 `[quick_actions]` / `[window_control]` 仍会播种出绑定列表。注释头里的
格式版本只约束**文件协议**——只有当文件本身的含义变了才递增，应用新增设置项不递增。

两条规则防止导入造成破坏：没有标记行的文件一律拒绝，否则一个碰巧是合法 TOML 的文件会被当成「全部
默认值」导入、把用户的设置洗掉；`restore_local_fields` 会保留本机的登录项、绝对日志路径、按键面板
的保存位置，以及剪贴板历史的存储决定（`enabled`、`max_entries`、`auto_expire_days`、
`clear_on_quit`）——否则把 `clipboard.enabled = false` 导入到开着该功能的机器上，会走功能的关闭
路径并删掉已存历史。再次导出对本版本理解的字段是无损的，对字节不是：未知字段在运行中的 `Config`
里没有存放之处。

## 菜单栏图标与重新打开

「隐藏菜单栏图标」（`startup.hide_menu_bar_icon`）是在**活着的**状态项上设置
`NSStatusItem.isVisible = NO`，而不是销毁它，因此菜单标题刷新、剪贴板置顶项的勾选状态和主菜单
的快捷键在图标隐藏期间都照常工作。这个开关会随导出/导入一起走（它是显示偏好，不像开机自启那样属于
本机注册）。

图标隐藏后应用不能变得不可达：切换浮窗底栏的齿轮与剪贴板面板的齿轮会打开对应的设置页；再次激活
应用（访达、聚焦、`open -a`）由 `applicationShouldHandleReopen:hasVisibleWindows:` 处理，它会打开
设置窗口，且该回调返回 NO，避免 AppKit 再执行一次通用的 reopen。直接再启动二进制路径不是这条路径：
第二个进程会被单实例锁拒绝并退出，运行中的实例根本看不到它。

## Finder 上下文菜单的扩展生命周期

**注册了扩展 ≠ 扩展能跑（2026-10-23 实测）。** Finder 并不直接运行 appex：它让 launchd 启动一个
每次请求独立的服务实例 `gui/<uid>/<appex bundle id>.<request uuid>`，而 launchd 会缓存这个实例的
可执行路径。某个 worktree 跑过一次扩展，就会留下一个指向**它自己** appex 路径的实例；把这个
worktree 删掉之后，之后的每次请求都重新 bootstrap 同一个 bundle id，launchd 回 "will use existing"
并沿用那条死路径，接着报 `Missing executable detected`，spawn 直接失败。此时 PlugInKit 仍然显示
扩展已勾选（`+`），系统设置里的开关也还是开着的，菜单却静默为空——只有 unified log 里留着证据。
`pluginkit -a` 修不了这个问题：它只是新增一条记录，不会替换一条被钉住路径的实例。

因此 `scripts/lib/finder-extension.sh`（由 `dev-restart.sh` 引入，由
`scripts/finder-extension-selftest.sh` 自测）**只在 launchd 为该实例钉住的程序路径已经不存在、launchd 也没有
为它报告任何活动进程、且状态不是 running 时**才移除它——这正是 Finder 自己无法恢复、也是事故唯一出现过的
形态；程序仍在的实例一律保留，不管属于谁。自测通过一个可选的标签允许清单把移除收窄到自己创建的实例
（真实 launchd 列表照样读取），因此不会动别的 App 的服务。
注册完新签名的 appex 之后，脚本会停掉**自己 appex** 的扩展进程（cargo 期间 Finder 可能已经拉起了旧版本）；
只有当这个 appex 完全没有扩展进程时才重启 Finder（重启会关掉所有窗口），或由
`--reload-finder-extension` 显式要求。有两样东西永远不碰：宿主应用自己的 launchd 实例
（`application.<host bundle id>.<pid>.<pid>`——bootout 它会让应用继续运行但日志 fd 已 unlink，
且 `--whose-instance` 会变成 UNVERIFIED）和属于别的 appex 的扩展进程（打包版、其他 worktree）。
脚本会直接报告扩展进程在不在，而不是让"已勾选"冒充"能用"。

**应用更新后的选举恢复。** 替换 .app 会让 macOS 关掉扩展（系统记住的是它发现的那个插件实例的选举，
不是新 bundle 的）。主应用会通过 pluginkit -e use 恢复一次，但只在能证明"这个选举属于我们这次更新之前的
用户选择"时才做：SPUUpdaterDelegate 的安装生命周期钩子（willInstallUpdate:、willInstallUpdateOnQuit:）
把 appcast item 的 CFBundleVersion 作为预期目标 build，连同当时读到的选举和功能开关写成一条事务；第一个
build 等于该目标的启动执行恢复并记下"已尝试"。安装阶段取消（安装弹窗里的 Skip，对应
SUInstallationCanceledError）会撤销事务；Later/Dismiss 保留事务（退出时仍可能安装）。手动换包、build 不匹配、
没有事务的路径一律不恢复——用户退出应用后的改动和更新造成的关闭无法区分，所以只恢复能归因于自己更新的那部分。
开发渠道由 scripts/dev-restart.sh 在删除 bundle 之前写同一种记录，并与 Rust 解析器共用
testdata/finder-ext-transaction.toml 这一份字节。调试选举（!）与未知状态保持原状。恢复失败时设置页显示
"更新后未能自动恢复"，用户仍然知道要手动处理。

## 构建与测试

开发期间常规的启动方式是 `scripts/dev-restart.sh`。它构建开发版 `.app`，**只在输入（构建产物、拷入包的内容、签名身份）变化时**重新组装并用 **Apple 签发**的身份签名（`CODESIGN_IDENTITY` 可覆盖；签名不带安全时间戳，所以本地构建不依赖 Apple 的时间戳服务），随后交给用户级 `launchd` 启动。**只接受 Apple 签发与自签名两种身份，ad-hoc 一律拒绝**；Apple 身份签名失败时**构建失败**（除非显式 `--allow-signing-fallback` 要求退回自签名）。签名身份稳定，辅助功能/屏幕录制授权与钥匙串项的授权才能跨重建保留；输入没变就复用现有包，重启不会重置这些授权。

**启动是否成功由运行中的进程自己证明，而不是读磁盘上的 plist。** 脚本等待应用自己写出的 `[launch] pid=… executable=… version=… bundle=…` 记录——这行由进程自己写，因此只可能描述写下它的那个进程——并在 pid、可执行路径或版本对不上、或进程写完就退出时判定失败。日志窗口不可用时（已轮转、被截断、读不到），本次运行报告 `build timestamp: unverified` 而不是通过：那是报告，不是通过。汇报时用脚本打印的 `build-version`，它取自进程自己的报告。`--check` 会验证这样一次启动、随后把它停掉，既不留下进程也不留下 launchd 任务。

**跨 worktree 同一时刻只允许一次构建/测试/启动事务。** 所有 worktree 共用一个 bundle id、一个 launchd label 和一份应用日志——正是这一点让 TCC 授权与钥匙串 ACL 跨重建保持有效——所以两个并发运行会争抢同一个实例。脚本在停任何东西之前，先在 git common 目录里取得 `lockf` 声明，最多等待 `--lock-wait=<秒>`（默认 900），超时以退出码 75 失败。该声明只覆盖这次事务：脚本留下的应用**不受保护**，下一次运行可能把它换掉。`scripts/dev-lock-selftest.sh` 会离线检查这份声明，包括跨 worktree 的情形。

单元测试默认无 GUI 依赖；剪贴板图片/历史测试夹具使用按进程、按线程隔离的系统临时目录。请通过 `scripts/cargo-test.sh` 运行：过滤器匹配不到任何测试时 `cargo test` 仍以 0 退出并打印 `running 0 tests ... ok`，过滤器写错也会被当成通过——这个包装会统计实际执行的测试数，一个都没跑就判为失败。它把参数原样转给 `cargo test`，所以带过滤器时保护依然生效。

CG/AX **冒烟测试**标记为 `#[ignore]`，需要 GUI 会话和辅助功能权限：

```sh
cargo test -- --ignored
```

在 macOS GUI 会话中，真实的 AppKit 设置页冒烟测试可以遍历所有设置页并执行相同的布局后置检查，无需手工点击：

```sh
cargo build
cargo test settings_layout_smoke -- --ignored
```

它会以 `--smoke-settings-layout` 启动 debug 二进制，在主线程打开真实设置窗口，遍历全部页面，校验其子视图 frame 后退出。

浮窗运行路径也有一个被忽略的子进程冒烟测试。先运行 `cargo build`，再执行 `cargo test overlay_runtime_smoke -- --ignored`；`--smoke-overlay` 会跳过单实例锁，避免已有开发版实例导致测试未执行却误判通过。

**M2 的 e2e 场景**放在 `scripts/e2e/*.sh`，统一通过 `scripts/e2e/run-all.sh` 运行：它会自动发现该目录下所有可执行脚本，按顺序跑选中的那些。场景在头部声明自己会造成哪种打扰，每种打扰有独立开关，**互不代替、可叠加（全部满足才跑）**：`# E2E_STEALS_FOCUS=1`（经系统事件流注入真实全局热键，或把 app 激活到前台）需要 `--include-focus`；`# E2E_COVERS_SCREEN=1`（在屏幕上钉覆盖全屏的背景板或抓取屏幕内容）需要 `--include-screen`；`# E2E_CHANGES_PREFS=1`（改系统偏好或用户配置）需要 `--include-prefs`。标记必须独占一行，行尾带注释就不再是标记。`--list` 只打印本次会跑哪些场景。应用通过 `--e2e-state=<path>` 写出 JSON 快照，把脚本无法从辅助功能读到的内部事实自己讲出来；脚本对这些快照加真实 WindowServer 状态做断言；断言「已加密」的场景仍必须自己读磁盘文件，因为应用自述不算证据。

### 更新提示的布局验证

四个开发开关可以在不发布版本的情况下走到更新界面。它们都经由 `scripts/dev-restart.sh` 的 argv 透传（脚本不认识的参数原样传给应用），只对当次启动生效。

**提示有两套布局，标题缺陷只存在于其中一套。** 设置窗口关闭时，更新流程渲染进 640pt 的独立窗口；设置窗口停在「关于」页时，它内联渲染进一个宿主视图，日志报出的宽度是 415pt（`[update-inline] host frame w=415.0`）。内联布局把每个稿件 frame 按 `415/640 = 0.648` 缩放安装，于是标题 576pt 的栏位变成 373.5pt，窄于 zh-Hans 标题 `有新的 Oh-My-Tab Dev 版本可用！` 在 26pt 粗体下的 387pt。只看独立窗口的检查因此看不到这个缺陷：测量和验证都必须走内联路径。

所有提示标题现在都由 `prompt_heading_frame` 与 `prompt_heading_field` 生成：按窗口宽度算栏位、换行而不截断、并按**安装宽度**（稿件宽度乘安装比例）测量高度。被替换的五个构造函数各自硬编码了 456、496 或 576pt 乘 28 或 32pt。

`--check-update-on-launch` 在启动后一秒发起一次真实更新检查，与「关于」页按钮是同一次调用。它只在「关于」页可见时才执行，避免提示落到独立窗口。延迟是必需的：`run()` 在 `NSApplication run` 之前到达该点，而 `check_for_updates` 交给 Sparkle 的是延迟的 `performSelectorOnMainThread:`，在没有 run loop 旋转时会被丢弃。一次性 `NSTimer` 只在循环跑起来后触发。

只有构建号低于 feed 提供的最新版本时才会弹出提示。开发包只在输入变化时用新的 UTC 时间戳重新打包，而 `SPARKLE_BUILD_VERSION` 不在那份指纹里。复用的包保留打包时的号，通常正是 feed 已有的号，于是检查结果为「已是最新」、不弹提示。先改一个源文件，或核对脚本打印的 `build-version:` 是否早于 feed 最新项。`~/Library/Logs/oh-my-tab/oh-my-tab.log` 记录整个过程，没有弹出提示时从该文件诊断。

`--dump-update-prompts=<dir>` 由 `--smoke-update-prompts` 运行器读取，把可用、已下载、安装中以及仅信息这四种提示状态在每种语言下各写成一张 <dir> 下的 PNG：

```sh
cargo build
./target/debug/oh-my-tab --smoke-update-prompts --dump-update-prompts=/tmp/prompts
```

运行器会显示真实视图层级并在一次启动内销毁它，屏幕截图抓不到；改用 `cacheDisplayInRect:` 记录视图，布局缺陷因此变成审查者可以打开的文件。裸 `target/debug` 二进制没有 bundle，标题里显示的是回退应用名，而不是 `Oh-My-Tab Dev`。

另外两个开关负责给**内联**布局留证：`--dump-inline-prompt=<dir>` 在提示构建完成后把「关于」页宿主视图写成 `<dir>/inline-<locale>.png`；`--scroll-about-to-updates` 在启动两秒后把该页滚动到展开的更新卡片，用于比页面矮的窗口。两者都不作用于普通启动。

**+0 返回值不是被拥有的对象。** `bitmapImageRepForCachingDisplayInRect:` 与 `representationUsingType:properties:` 都返回 autoreleased 对象；导出辅助函数曾释放了那个位图，导致下一次 run loop 的 autorelease pool 弹出时在 `objc_release` 里以 `EXC_BAD_ACCESS` 崩溃。`alloc`/`init` 得到的是 +1，必须在 `addSubview:` 持有它之后再释放，`prompt_heading_field` 在每个调用处都做了这一步平衡。

```sh
SPARKLE_BUILD_VERSION=20261101000000 scripts/dev-restart.sh \
  --no-onboarding --open-settings=about \
  --check-update-on-launch --dump-inline-prompt=/tmp/out
```

### 本地化与布局 QA

`scripts/dev-restart.sh` 构建的 Debug 版会在语言下拉框中加入 `[TEST] English x3` 选项。选中后会把每一条英文 UI 文案重复三遍，便于在真实设置窗口中检查超长下拉项及其所在行、卡片。`scripts/release-dev.sh` 构建的优化开发包通过 `dev-long-text` Cargo feature 包含同一夹具；正式发布脚本不启用它。旧的 `--pseudo-locale` 开关仍可用于仅限 debug 的符号膨胀。

在 debug 构建中用 `--layout-debug` 启动可开启运行时设置页断言；同级交互控件与标签/控件相交，或 frame 越出 document 时会立即失败，并给出页面名和出错的 frame。原生控件内部的子视图不会参与同级比较。

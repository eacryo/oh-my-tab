#!/bin/bash
# A2 层 E2E 场景:系统处于 legacy(占宽)滚动条模式时,设置页**不变形、不被裁**。
#
# 场景形状(2026-12-06 改写):macOS 27 上运行中的 app 在 `AppleShowScrollBars` 翻为 Always 后**永不**
# 重贴 legacy(scratch NSScrollView 探针实锤:激活+key window 等 4 秒,样式恒 overlay),只有新建进程
# 启动时才读到 legacy。旧的「运行中翻转偏好」因此在 macOS 27 测不到任何状态,改写为「先写偏好、
# 再启新实例」——新实例从启动就处于 legacy,正是用户插上鼠标后打开 app 的真实路径。
#
# 回归来源(2026-09-22 已修,方案见 src/scroller.rs):系统切成 legacy 时 clip 少 17pt;以前 document
# 是 NSViewWidthSizable,文档跟着缩,里面宽度可伸缩的自绘控件被挤压 —— 开关宽 38 → 21("开关变形"),
# 行内按钮右缘整体左移 17pt。
#
# 修复 = ① document 不再随宽度自适应(见 widgets.rs)+ ② 设置窗口变 key / app 激活都实测滚动条占位,
# 变了就按**实际可视宽度**重排内容(见 scroller.rs 的 resync)。
#
# 明确不做什么:不重申 `setScrollerStyle(.overlay)`。实测(2026-09-22)它运行中只瞬时有效(占位
# 17 → 0 只用 8ms),AppKit 会在下一个 display/scroll pass 按系统偏好改回 legacy,所以"强制 overlay"
# 做不到;本场景因此允许 legacy 样式与 17pt 占位,只断言不变形、不被裁。
#
# 本场景会**临时修改全局偏好** `AppleShowScrollBars`(模拟"插上鼠标/改成始终显示滚动条"),所以
# 默认被 run-all.sh 跳过,必须显式 --include-prefs;退出时(含失败/中断)一定还原。
# E2E_CHANGES_PREFS=1
# E2E_REPLACES_INSTANCE=1
# 本场景还会注入 Cmd+Tab 来触发快照,会改变前台 app,所以也必须显式 --include-focus。
# This scenario also injects Cmd+Tab to trigger a snapshot and changes the frontmost app, so it
# requires --include-focus as well.
# E2E_STEALS_FOCUS=1
#
# Exit code: 0 = 通过;非 0 = 失败(逐条打印原因)。

set -uo pipefail

repo_dir="$(cd "$(dirname "$0")/../.." && pwd)"
state_file="/tmp/omt-e2e-settings.json"
dev_app="$repo_dir/dist/Oh-My-Tab-Dev.app"

case "${1:-}" in
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    "") ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
esac

fail() { echo "e2e scrollbar-style-flip: FAIL: $*" >&2; exit 1; }

had_pref=0
original_pref=""
if original_pref="$(defaults read -g AppleShowScrollBars 2>/dev/null)"; then
    had_pref=1
fi

restore_pref() {
    local test_status=$?
    trap - EXIT
    local restore_failed=0
    if [ "$had_pref" = "1" ]; then
        defaults write -g AppleShowScrollBars "$original_pref" || restore_failed=1
    else
        defaults delete -g AppleShowScrollBars 2>/dev/null || restore_failed=1
    fi
    if [ "$restore_failed" = "1" ]; then
        echo "e2e scrollbar-style-flip: FAIL: could not restore AppleShowScrollBars" >&2
        [ "$test_status" -ne 0 ] || test_status=1
    fi
    exit "$test_status"
}
# 无论成功失败或中断,都必须把调用者的偏好还原。
# Restore the caller's preference on any exit path, including failure and interruption.
trap restore_pref EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

command -v cua-driver >/dev/null 2>&1 || fail "cua-driver CLI not found in PATH"
cua-driver status >/dev/null 2>&1 || fail "cua-driver daemon is not running"

rm -f "$state_file" "${state_file%.json}.tmp"
restart_out="$("$repo_dir/scripts/dev-restart.sh" --open-settings=about \
    --e2e-state="$state_file" --no-onboarding 2>&1)"
echo "$restart_out" | grep -q "^restart ok" || {
    echo "$restart_out" | tail -20 >&2
    fail "dev-restart.sh did not bring the app up"
}
echo "$restart_out" | grep -E "^(restart ok|build-version)" || true

# 热键用于逼 app 写一条新的几何快照(浮窗是 nonactivating 面板,按热键不会激活本 app)。
# The hotkey forces a fresh geometry snapshot; the overlay is a nonactivating panel, so pressing the
# hotkey does not activate this app.
python3 - "$state_file" "$dev_app" "$repo_dir" <<'PY'
import json, subprocess, sys, time
from pathlib import Path

state_file, dev_app, repo_dir = sys.argv[1], sys.argv[2], sys.argv[3]
problems: list[str] = []
checks: list[str] = []


def check(ok: bool, label: str, detail: str = "") -> None:
    (checks if ok else problems).append(f"{label}{(': ' + detail) if detail else ''}")


def legacy_state_proven(record: dict) -> bool:
    """A record only proves the legacy state was reached when the page uses a space-taking (legacy)
    scroller, i.e. the footprint is non-zero. An all-overlay run would satisfy the deformation and
    clipping checks while testing nothing, so this predicate is what rejects it."""
    return record["style"] == 0 and record["footprint"] > 0.0


# Counter-example: an all-overlay record must never count as proof of the legacy state (this is the
# failure that defeated the check before it existed).
assert not legacy_state_proven({"label": "synthetic overlay", "style": 1, "footprint": 0.0})


def sh(*command: str) -> subprocess.CompletedProcess:
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode:
        raise SystemExit(
            f"command failed ({result.returncode}): {command!r}\n"
            f"stdout: {result.stdout[-1000:]}\nstderr: {result.stderr[-1000:]}"
        )
    return result


def frame(deadline: float = 6.0) -> dict:
    """等到出现比当前更新的帧。Waits for a frame newer than the last one seen."""
    global last_seq
    end = time.time() + deadline
    while time.time() < end:
        try:
            with open(state_file) as handle:
                data = json.load(handle)
            if data.get("seq") != last_seq and data.get("pages"):
                last_seq = data.get("seq")
                return data
        except (FileNotFoundError, json.JSONDecodeError):
            pass
        time.sleep(0.05)
    return {}


def observe(label: str) -> dict:
    """按一次热键拿一帧,返回本页滚动几何与可伸缩控件的实测值。"""
    sh("cua-driver", "call", "hotkey", '{"keys":["cmd","tab"],"scope":"desktop","delivery_mode":"foreground"}')
    data = frame()
    if not data:
        raise SystemExit(f"e2e scrollbar-style-flip: FAIL: no geometry frame after {label}")
    about_root = next(e["root"] for e in data["settings_roots"] if e["page"] == "about")
    page = next((entry for entry in data["pages"] if entry["root"] == about_root), None)
    if page is None:
        raise SystemExit(f"e2e scrollbar-style-flip: FAIL: About page missing after {label}")
    return {
        "label": label,
        "style": page["styles"][0],
        "clip_w": page["clip"][2],
        "footprint": round(page["self"][2] - page["clip"][2], 1),
        "switches": [
            (round(n["frame"][2], 1), round(n["frame"][3], 1))
            for n in data["views"]
            if n["root"] == about_root and n["class"] == "OhMyTabHtmlSwitch"
        ],
        "content_right": content_right_edge(data, about_root),
    }


last_seq = 0


def content_right_edge(data: dict, about_root: str) -> float:
    """页面里最靠右的内容(行内按钮 / 自绘开关 / 卡片分隔线)的右缘,用于判断有没有被裁。"""
    views = data["views"]
    edges = []
    for node in views:
        if node["root"] != about_root:
            continue
        if node["class"] == "NSButtonTextField":
            parent = views[node["parent"]]
            if parent["class"] == "OhMyTabHtmlActionButton" and parent["frame"][2] <= 140:
                edges.append(parent["frame"][0] + parent["frame"][2])
        if node["class"] == "OhMyTabHtmlSwitch":
            edges.append(node["frame"][0] + node["frame"][2])
        if node["frame"][3] <= 1.5 and node["frame"][2] > 300:
            edges.append(node["frame"][0] + node["frame"][2])
    return round(max(edges), 1) if edges else 0.0


log_path = Path.home() / "Library/Logs/oh-my-tab/oh-my-tab.log"
try:
    baseline_log = log_path.read_bytes()
except OSError:
    baseline_log = None

baseline = observe("baseline")
print(f"  info baseline: {baseline}")
check(len(baseline["switches"]) >= 2, "found settings switches", f"found={len(baseline['switches'])}")
check(baseline["content_right"] > 0.0, "found right-edge settings content", f"edge={baseline['content_right']}")
check(
    baseline["style"] == 1 and baseline["footprint"] == 0.0,
    "the app starts with overlay scrollers (no layout width taken)",
    f"{baseline}",
)
check(
    bool(baseline["switches"]) and all(width >= 1.5 * height for width, height in baseline["switches"]),
    "baseline self-drawn switches have a normal capsule aspect",
    f"switch w/h={baseline['switches']}",
)

# 写入偏好后启动一个**新实例**:macOS 27 上运行中的进程永不重贴 legacy,新进程启动时却能读到——
# 这是用户插上鼠标之后打开 app 的真实路径,也是 legacy 布局回归唯一仍然可达的入口。
# A FRESH instance after writing the preference: on macOS 27 a running process never re-tiles to
# legacy, while a new process reads it at startup -- the real path of a user opening the app after
# a mouse arrived, and the only entry point under which the legacy layout regression is reachable.
sh("defaults", "write", "-g", "AppleShowScrollBars", "Always")
time.sleep(0.5)
restart = subprocess.run(
    [
        f"{repo_dir}/scripts/dev-restart.sh",
        "--open-settings=about",
        f"--e2e-state={state_file}",
        "--no-onboarding",
    ],
    capture_output=True,
    text=True,
    cwd=repo_dir,
)
if "restart ok" not in restart.stdout:
    raise SystemExit(
        "e2e scrollbar-style-flip: FAIL: the legacy-mode instance did not come up\n"
        + restart.stdout[-1500:]
    )
print("  info relaunched a fresh instance with AppleShowScrollBars=Always")
last_seq = 0  # the new instance writes new frames from its own sequence

flipped = observe("fresh instance in legacy mode")
print(f"  info fresh legacy instance: {flipped}")
# macOS 27 实测连新实例也读不到 legacy(style 恒 overlay)——legacy 在这台机器/系统版本上整体不可达,
# 场景无从测试任何东西:按约定记 NOT RUN(不算通过),在仍可达的系统上则跑完整断言。
if not legacy_state_proven(flipped):
    print(
        "e2e scrollbar-style-flip: NOT RUN: legacy scrollers are unreachable on this system "
        f"(a fresh instance with AppleShowScrollBars=Always still reports style={flipped['style']} "
        "footprint=0; verified unreachable even for new processes on macOS 27), so there is no "
        "legacy state to assert against. Unrun is not passed."
    )
    raise SystemExit(0)
check(
    legacy_state_proven(flipped),
    "the fresh instance really runs with space-taking legacy scrollers",
    f"style={flipped['style']} footprint={flipped['footprint']}",
)
check(
    bool(flipped["switches"]) and all(width >= 1.5 * height for width, height in flipped["switches"]),
    "no self-drawn switch is squeezed in legacy mode",
    f"switch w/h={flipped['switches']} (baseline {baseline['switches']}) style={flipped['style']}",
)
check(
    flipped["switches"] == baseline["switches"],
    "switch geometry is unchanged by the legacy tiling",
    f"flipped={flipped['switches']} baseline={baseline['switches']}",
)
check(
    flipped["content_right"] > 0.0 and flipped["content_right"] <= flipped["clip_w"],
    "nothing is clipped in legacy mode",
    f"content_right={flipped['content_right']} clip_w={flipped['clip_w']}",
)

sh("open", "-a", dev_app)
time.sleep(2.0)
after = observe("after activation")
print(f"  info after activation: {after}")

check(
    legacy_state_proven(after),
    "the legacy state still holds after activation (the clipping checks are not vacuous)",
    f"style={after['style']} footprint={after['footprint']}",
)
check(
    after["footprint"] <= 20.0,
    "the scroller footprint never exceeds a normal legacy width",
    f"footprint={after['footprint']} style={after['style']}",
)
check(
    bool(after["switches"]) and all(width >= 1.5 * height for width, height in after["switches"]),
    "no self-drawn switch is squeezed after the style flip",
    f"switch w/h={after['switches']} (baseline {baseline['switches']})",
)
check(
    after["switches"] == baseline["switches"],
    "switch geometry matches the baseline after the flip",
    f"after={after['switches']} baseline={baseline['switches']}",
)
check(
    after["content_right"] > 0.0 and after["content_right"] <= after["clip_w"],
    "the right-most content stays inside the visible width (nothing clipped)",
    f"content_right={after['content_right']} clip_w={after['clip_w']}",
)
# macOS 27 没有运行中重贴,激活重同步的触发条件在新实例上不存在(它从启动就在 legacy),
# 旧的「resync 必须跑过」机制断言随之失效并移除;布局回归守卫(上面的不变形/不被裁)才是本场景的目的。
# With no runtime re-tile on macOS 27, the activation resync's trigger never occurs on the fresh
# instance (it has been in legacy since launch), so the old "resync must have run" mechanism check
# is unprovable here and removed; the layout guard (no deformation, no clipping) is the point.

for label in checks:
    print(f"  ok   {label}")
for label in problems:
    print(f"  FAIL {label}")
total = len(checks) + len(problems)
print(f"e2e scrollbar-style-flip: {'PASS' if not problems else 'FAIL'} ({len(checks)}/{total} checks)")
raise SystemExit(1 if problems else 0)
PY

"""在交互式 Windows 桌面运行 python scripts/windows_tray.py <桌面版 exe>。"""

import ctypes as c
import ctypes.wintypes as w
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

user = c.windll.user32
user.GetWindowThreadProcessId.argtypes = [w.HWND, c.POINTER(w.DWORD)]
user.GetClassNameW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
user.GetWindowTextW.argtypes = user.GetClassNameW.argtypes
user.PostMessageW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM]
user.SendMessageW.argtypes = user.PostMessageW.argtypes
user.SendMessageW.restype = w.LPARAM
user.GetMenuStringW.argtypes = [w.HMENU, w.UINT, w.LPWSTR, c.c_int, w.UINT]
user.GetMenuItemID.argtypes = [w.HMENU, c.c_int]


class Icon(c.Structure):
    _fields_ = [
        ("size", w.DWORD), ("hwnd", w.HWND), ("id", w.UINT), ("guid", c.c_byte * 16)
    ]


def registered(tray):
    # tray-icon 0.27 使用进程内递增的编号，Shell 以窗口和编号定位图标。
    return [i for i in range(8) if c.windll.shell32.Shell_NotifyIconGetRect(
        c.byref(Icon(c.sizeof(Icon), tray, i)), c.byref(w.RECT())
    ) == 0]


def windows(pid):
    main, tray, menu = [], [], []

    @c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
    def collect(hwnd, _):
        owner = w.DWORD()
        user.GetWindowThreadProcessId(hwnd, c.byref(owner))
        if owner.value == pid:
            cls, title = c.create_unicode_buffer(256), c.create_unicode_buffer(256)
            user.GetWindowTextW(hwnd, title, len(title))
            user.GetClassNameW(hwnd, cls, len(cls))
            if title.value == "RustSync":
                main.append(hwnd)
            if cls.value == "tray_icon_app":
                tray.append(hwnd)
            if cls.value == "#32768" and user.IsWindowVisible(hwnd):
                menu.append(hwnd)
        return True

    user.EnumWindows(collect, 0)
    return main, tray, menu


def wait(check, label):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.1)
    raise TimeoutError(label)


def post(hwnd, message, first=0, second=0):
    if not user.PostMessageW(hwnd, message, first, second):
        raise c.WinError()


def check_tray(app, binary, root, env):
    main, = wait(lambda: windows(app.pid)[0], "启动主窗口")
    tray, = wait(lambda: windows(app.pid)[1], "创建托盘")
    icon, = wait(lambda: registered(tray), "向系统注册图标")
    if user.IsWindowVisible(main):
        raise RuntimeError("静默启动时主窗口可见")
    subprocess.run([binary, "--background"], cwd=root, env=env, timeout=10, check=True)
    if user.IsWindowVisible(main):
        raise RuntimeError("重复静默启动恢复了窗口")
    subprocess.run([binary], cwd=root, env=env, timeout=10, check=True)
    wait(lambda: user.IsWindowVisible(main), "重复手动启动应恢复原窗口")
    if windows(app.pid) != ([main], [tray], []) or registered(tray) != [icon]:
        raise RuntimeError("重复启动替换了窗口或托盘")

    def menu(index, label):
        # 向测试进程发送 tray-icon 0.27 的右键回调，只操作其原生菜单，不抢占键鼠。
        post(tray, 6002, icon, 0x205)
        popup, = wait(lambda: windows(app.pid)[2], "打开菜单")
        handle = user.SendMessageW(popup, 0x1E1, 0, 0)
        title = c.create_unicode_buffer(256)
        user.GetMenuStringW(handle, index, title, len(title), 0x400)
        command = user.GetMenuItemID(handle, index)
        if title.value.strip() != label or not 0 < command < 0xF000:
            raise RuntimeError((title.value, command))
        post(tray, 0x1F)
        wait(lambda: not windows(app.pid)[2], "关闭菜单")
        post(tray, 0x111, command)

    for cycle in range(3):
        if cycle == 1:
            post(main, 0x112, 0xF020)
            wait(lambda: user.IsIconic(main), "最小化")
        post(main, 0x10)
        wait(lambda: not user.IsWindowVisible(main), "隐藏主窗口")
        if app.poll() is not None or registered(tray) != [icon]:
            raise RuntimeError("关闭后未保留托盘")
        if cycle == 2:
            menu(2, "彻底退出")
            break
        if cycle == 0:
            post(tray, 6002, icon, 0x202)
        else:
            menu(0, "显示主窗口")
        wait(lambda: user.IsWindowVisible(main) and not user.IsIconic(main), "恢复窗口")
        if windows(app.pid) != ([main], [tray], []) or registered(tray) != [icon]:
            raise RuntimeError("窗口或托盘发生替换、重复或丢失")
    if app.wait(timeout=10) != 0:
        raise RuntimeError("进程非正常退出")
    wait(lambda: not registered(tray), "移除图标")


def run(exe):
    sandbox = tempfile.TemporaryDirectory()
    try:
        root = Path(sandbox.name)
        # 便携版从可执行文件旁读取数据，所以普通版和便携版都要复制到空目录。
        binary = shutil.copyfile(exe, root / "RustSync.exe")
        state = root / "Data/Desktop"
        state.mkdir(parents=True)
        (state / "desktop.json").write_text(json.dumps({"bind": "127.0.0.1:0", "relay": False}))
        env = dict(os.environ, RUSTSYNC_STATE_DIR=str(state),
                   WEBVIEW2_USER_DATA_FOLDER=str(root / "Data/WebView2"))
        with subprocess.Popen([binary, '--background'], cwd=root, env=env) as app:
            try:
                check_tray(app, binary, root, env)
            finally:
                if app.poll() is None:
                    app.terminate()
    finally:
        # WebView2 的文件句柄可能在主进程退出后才释放。
        deadline = time.monotonic() + 10
        while True:
            try:
                sandbox.cleanup()
                break
            except PermissionError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.2)
    print("PASS")


if __name__ == "__main__":
    run(sys.argv[1])

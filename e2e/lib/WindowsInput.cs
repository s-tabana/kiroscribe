// Windows PowerShell 5.1 から呼び出す、E2E 用の Windows API。
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class KiroscribeWindow {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  delegate bool EnumProc(IntPtr hwnd, IntPtr data);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc callback, IntPtr data);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder title, int count);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll", SetLastError = true)] static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
  [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);

  static bool Visible(IntPtr hwnd, uint pid) {
    uint owner;
    return GetWindowThreadProcessId(hwnd, out owner) != 0 && owner == pid && IsWindowVisible(hwnd);
  }

  // カーソルと同じ物理ピクセルで位置を取得する。呼び出し元は操作ごとに終了する。
  public static void UsePhysicalPixels() {
    if (SetThreadDpiAwarenessContext(new IntPtr(-3)) == IntPtr.Zero)
      throw new InvalidOperationException("SetThreadDpiAwarenessContext");
  }

  public static IntPtr Find(uint pid, string title, int maxWidth) {
    IntPtr target = IntPtr.Zero;
    bool completed = EnumWindows(delegate(IntPtr hwnd, IntPtr data) {
      RECT r;
      if (!Visible(hwnd, pid) || !GetWindowRect(hwnd, out r)) return true;
      int width = r.Right - r.Left;
      if (width > maxWidth || (width <= 16 && r.Bottom - r.Top <= 16)) return true;
      if (!String.IsNullOrEmpty(title)) {
        var name = new StringBuilder(title.Length + 2);
        GetWindowText(hwnd, name, name.Capacity);
        if (!String.Equals(name.ToString(), title, StringComparison.OrdinalIgnoreCase)) return true;
      }
      target = hwnd;
      return false;
    }, IntPtr.Zero);
    if (!completed && target == IntPtr.Zero) throw new InvalidOperationException("EnumWindows");
    return target;
  }

  public static int[] ReadRect(IntPtr hwnd, uint pid) {
    RECT r;
    if (!Visible(hwnd, pid)) throw new InvalidOperationException("対象のウィンドウが表示されていません。");
    if (!GetWindowRect(hwnd, out r)) throw new Win32Exception();
    return new int[] { r.Left, r.Top, r.Right - r.Left, r.Bottom - r.Top };
  }

  [DllImport("user32.dll", SetLastError = true)] static extern IntPtr SendMessageTimeoutW(IntPtr hwnd, uint msg, IntPtr w, IntPtr l, uint flags, uint ms, out IntPtr result);
  [DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr menu);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetMenuString(IntPtr menu, uint item, StringBuilder text, int max, uint flags);
  [DllImport("user32.dll")] public static extern uint GetMenuState(IntPtr menu, uint item, uint flags);
  [DllImport("user32.dll")] public static extern bool GetMenuItemRect(IntPtr hwnd, IntPtr menu, uint item, out RECT rect);

  public static IntPtr Menu(IntPtr hwnd) {
    IntPtr menu;
    // MN_GETHMENU。応答がない場合は SMTO_ABORTIFHUNG で待機を打ち切る。
    if (SendMessageTimeoutW(hwnd, 0x01E1, IntPtr.Zero, IntPtr.Zero, 2, 5000, out menu) == IntPtr.Zero)
      throw new InvalidOperationException("SendMessageTimeoutW (MN_GETHMENU)");
    return menu;
  }
}

public static class KiroscribeMouse {
  [StructLayout(LayoutKind.Sequential)] struct POINT { public int X, Y; }
  [DllImport("user32.dll", SetLastError = true)] static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll", SetLastError = true)] static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);

  static readonly string state = Environment.GetEnvironmentVariable("KIROSCRIBE_MOUSE_STATE");

  static void Move(int x, int y) {
    if (!SetCursorPos(x, y)) throw new Win32Exception();
  }

  static void Release(int x, int y, uint up) {
    mouse_event(up, 0, 0, 0, UIntPtr.Zero);
    Thread.Sleep(100);
    Move(x, y);
    File.Delete(state);
  }

  public static void Restore() {
    var saved = File.ReadAllLines(state);
    Release(Int32.Parse(saved[0]), Int32.Parse(saved[1]), UInt32.Parse(saved[2]));
    POINT actual;
    if (!GetCursorPos(out actual) || actual.X != Int32.Parse(saved[0]) || actual.Y != Int32.Parse(saved[1]) || GetAsyncKeyState(1) < 0)
      throw new InvalidOperationException("マウスの状態が元に戻っていません。");
  }

  [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);

  // 強制終了でも親プロセスから復元できるよう、操作前に座標とボタンを保存する。
  static void Press(int x, int y, bool right, int delay, Action held) {
    POINT p;
    if (!GetCursorPos(out p)) throw new Win32Exception();
    uint up = right ? 0x0010u : 0x0004u;
    File.WriteAllLines(state + ".tmp", new[] { p.X.ToString(), p.Y.ToString(), up.ToString() });
    File.Move(state + ".tmp", state);
    try {
      Console.Error.WriteLine("SetCursorPos");
      Move(x, y);
      Thread.Sleep(delay);
      Console.Error.WriteLine(right ? "RIGHTDOWN" : "LEFTDOWN");
      mouse_event(right ? 0x0008u : 0x0002u, 0, 0, 0, UIntPtr.Zero);
      held();
    } finally {
      Console.Error.WriteLine(right ? "RIGHTUP / Restore" : "LEFTUP / Restore");
      Release(p.X, p.Y, up);
    }
  }

  public static void Click(int x, int y, bool right) {
    Press(x, y, right, 150, delegate { Thread.Sleep(60); });
  }

  public static void Drag(int x, int y, int dx, int dy) {
    Press(x, y, false, 200, delegate {
      Thread.Sleep(200);
      for (int i = 1; i <= 20; i++) {
        Console.Error.WriteLine("Drag {0}/20", i);
        if (i == 3 && Environment.GetEnvironmentVariable("KIROSCRIBE_PAUSE_DRAG") == "1") {
          Console.WriteLine("sample output");
          Thread.Sleep(90000);
        }
        Move(x + Convert.ToInt32(dx * i / 20.0), y + Convert.ToInt32(dy * i / 20.0));
        Thread.Sleep(30);
      }
      Thread.Sleep(200);
    });
  }
}

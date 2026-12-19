// Windows PowerShell 5.1 から呼び出す、E2E 用の Windows API。
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class KiroscribeWindow {
  [StructLayout(LayoutKind.Sequential)] struct RECT { public int Left, Top, Right, Bottom; }
  delegate bool EnumProc(IntPtr hwnd, IntPtr data);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc callback, IntPtr data);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder title, int count);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll", SetLastError = true)] static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
  [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);

  static bool Visible(IntPtr hwnd, uint pid) {
    uint owner;
    return GetWindowThreadProcessId(hwnd, out owner) != 0 && owner == pid && IsWindowVisible(hwnd);
  }

  // カーソルと同じ物理ピクセルで位置を取得する。呼び出し元は操作ごとに終了する。
  public static void UsePhysicalPixels() {
    if (SetThreadDpiAwarenessContext(new IntPtr(-3)) == IntPtr.Zero)
      throw new InvalidOperationException("SetThreadDpiAwarenessContext");
  }

  static double PhysicalPixels(int logical, uint dpi) {
    return logical * dpi / 96.0;
  }

  public static bool FitsWidth(int width, int maxWidth, uint dpi) {
    return dpi != 0 && width <= PhysicalPixels(maxWidth, dpi);
  }

  public static int[] GrabPoint(int[] rect, int x, int y, uint dpi) {
    if (dpi == 0) throw new InvalidOperationException("GetDpiForWindow");
    return new[] {
      rect[0] + Convert.ToInt32(PhysicalPixels(x, dpi)),
      rect[1] + Convert.ToInt32(PhysicalPixels(y, dpi))
    };
  }

  public static IntPtr Find(uint pid, string title, int maxWidth) {
    IntPtr target = IntPtr.Zero;
    bool completed = EnumWindows(delegate(IntPtr hwnd, IntPtr data) {
      RECT r;
      if (!Visible(hwnd, pid) || !GetWindowRect(hwnd, out r)) return true;
      int width = r.Right - r.Left;
      // 内部用ウィンドウの除外には、UI オートメーションと同じく物理ピクセルを使う。
      if (!FitsWidth(width, maxWidth, GetDpiForWindow(hwnd)) || (width <= 16 && r.Bottom - r.Top <= 16)) return true;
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
}

public sealed class KiroscribeMouse {
  [StructLayout(LayoutKind.Sequential)] struct POINT { public int X, Y; }
  [DllImport("user32.dll", SetLastError = true)] static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll", SetLastError = true)] static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);

  static readonly string state = Environment.GetEnvironmentVariable("KIROSCRIBE_MOUSE_STATE");

  static void Move(int x, int y) {
    if (!SetCursorPos(x, y)) throw new Win32Exception();
  }

  static void Release(int x, int y) {
    mouse_event(0x0004u, 0, 0, 0, UIntPtr.Zero);
    Thread.Sleep(100);
    Move(x, y);
    File.Delete(state);
  }

  public static void Restore() {
    var saved = File.ReadAllLines(state);
    Release(Int32.Parse(saved[0]), Int32.Parse(saved[1]));
  }

  readonly long startupMs;
  readonly Stopwatch timer;

  public KiroscribeMouse(long startupMs, Stopwatch timer) {
    this.startupMs = startupMs;
    this.timer = timer;
  }

  public void Log(string stage) {
    Console.Error.WriteLine("{0} ms: {1}", startupMs + timer.ElapsedMilliseconds, stage);
  }

  // 強制終了でも親プロセスから復元できるよう、操作前に座標を保存する。
  public void Drag(int x, int y, int dx, int dy) {
    POINT p;
    if (!GetCursorPos(out p)) throw new Win32Exception();
    File.WriteAllLines(state + ".tmp", new[] { p.X.ToString(), p.Y.ToString() });
    File.Move(state + ".tmp", state);
    try {
      Log("SetCursorPos");
      Move(x, y);
      Thread.Sleep(200);
      Log("LEFTDOWN");
      mouse_event(0x0002u, 0, 0, 0, UIntPtr.Zero);
      Thread.Sleep(200);
      for (int i = 1; i <= 20; i++) {
        Log("Drag " + i + "/20");
        Move(x + Convert.ToInt32(dx * i / 20.0), y + Convert.ToInt32(dy * i / 20.0));
        Thread.Sleep(30);
      }
      Thread.Sleep(200);
    } finally {
      Log("LEFTUP / Restore");
      Release(p.X, p.Y);
    }
  }
}

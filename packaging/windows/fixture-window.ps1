# WinUI may open a second top-level window before the XAML window. Restrict
# discovery to the process, the current desktop and the expected WinUI class.
if (!('CoevonFixtureWindow' -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class CoevonFixtureWindow {
 [DllImport("kernel32",SetLastError=true)] public static extern IntPtr OpenProcess(uint access,bool inherit,uint pid);
 [DllImport("kernel32",SetLastError=true)] public static extern bool GetExitCodeProcess(IntPtr proc,out uint code);
 [DllImport("kernel32")] public static extern bool CloseHandle(IntPtr proc);
 public delegate bool Visitor(IntPtr h, IntPtr l);
 [DllImport("kernel32")] static extern uint GetCurrentThreadId();
 [DllImport("user32")] static extern IntPtr GetThreadDesktop(uint threadId);
 [DllImport("user32")] static extern bool EnumDesktopWindows(IntPtr desktop,Visitor cb,IntPtr l);
 [DllImport("user32")] public static extern bool IsIconic(IntPtr h);
 [DllImport("user32")] public static extern bool IsZoomed(IntPtr h);
 [DllImport("user32")] public static extern bool ShowWindowAsync(IntPtr h,int command);
 [DllImport("user32")] public static extern uint GetWindowThreadProcessId(IntPtr h,out uint p);
 [DllImport("user32")] static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32",CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h,StringBuilder text,int n);
 [DllImport("user32",CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h,StringBuilder text,int n);
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern bool PostMessage(IntPtr h,uint m,IntPtr w,IntPtr l);
 public static bool Close(IntPtr h,uint processId) {
  uint owner;
  return h!=IntPtr.Zero && GetWindowThreadProcessId(h,out owner)!=0 && owner==processId &&
         PostMessage(h,16,IntPtr.Zero,IntPtr.Zero);
 }
 public static IntPtr Find(uint processId,string title) {
  IntPtr found=IntPtr.Zero;
  var desktop=GetThreadDesktop(GetCurrentThreadId());
  if(desktop==IntPtr.Zero) return found;
  EnumDesktopWindows(desktop,(h,l)=>{ uint p; GetWindowThreadProcessId(h,out p);
   if(p!=processId || !IsWindowVisible(h)) return true;
   var cls=new StringBuilder(128);var text=new StringBuilder(512);
   GetClassName(h,cls,cls.Capacity);GetWindowText(h,text,text.Capacity);
   if(cls.ToString()!="WinUIDesktopWin32WindowClass" || !text.ToString().Contains(title))return true;
   found=h;return false;
  },IntPtr.Zero);return found;
 }
}
"@
}

function Wait-CoevonWindow([Diagnostics.Process]$Process, [string]$Executable, [DateTime]$Deadline, [string]$Title = 'Coevon') {
    do {
        $Process.Refresh()
        if ($Process.HasExited) { break }
        $handle = [CoevonFixtureWindow]::Find($Process.Id, $Title)
        if ($handle -ne [IntPtr]::Zero) {
            if ($Process.Path -ne $Executable) { throw 'Unexpected window executable' }
            return $handle
        }
        Start-Sleep -Milliseconds 40
    } while ([DateTime]::UtcNow -lt $Deadline)
    throw "Missing WinUI window for PID $($Process.Id)"
}

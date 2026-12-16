using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class BenchmarkCap {
    [StructLayout(LayoutKind.Sequential)]
    struct Basic {
        public long ProcessTime, JobTime;
        public uint Flags;
        public UIntPtr MinMemory, MaxMemory;
        public uint MaxProcesses;
        public UIntPtr Affinity;
        public uint Priority, Scheduling;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct Extended {
        public Basic Limits;
        public ulong ReadOps, WriteOps, OtherOps, ReadBytes, WriteBytes, OtherBytes;
        public UIntPtr ProcessMemory, JobMemory, PeakProcessMemory, PeakJobMemory;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct Startup {
        public uint Size;
        public IntPtr Reserved, Desktop, Title;
        public uint X, Y, XSize, YSize, XChars, YChars, Fill, Flags;
        public ushort ShowWindow, ReservedBytes;
        public IntPtr Extra, Input, Output, Error;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInfo { public IntPtr Process, Thread; public uint Pid, Tid; }
    [DllImport("kernel32", SetLastError=true)] static extern IntPtr CreateJobObject(IntPtr attributes, string name);
    [DllImport("kernel32", SetLastError=true)] static extern bool SetInformationJobObject(IntPtr job, int kind, ref Extended limits, uint size);
    [DllImport("kernel32", SetLastError=true)] static extern bool QueryInformationJobObject(IntPtr job, int kind, out Extended limits, uint size, IntPtr returned);
    [DllImport("kernel32", SetLastError=true)] static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool CreateProcess(string app, StringBuilder command, IntPtr pa, IntPtr ta, bool inherit, uint flags, IntPtr env, string cwd, ref Startup startup, out ProcessInfo process);
    [DllImport("kernel32", SetLastError=true)] static extern uint ResumeThread(IntPtr thread);
    [DllImport("kernel32", SetLastError=true)] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32", SetLastError=true)] static extern bool GetExitCodeProcess(IntPtr process, out uint result);
    [DllImport("kernel32", SetLastError=true)] static extern bool TerminateProcess(IntPtr process, uint code);
    [DllImport("kernel32")] static extern bool CloseHandle(IntPtr handle);
    static void Require(bool value) { if (!value) throw new Win32Exception(Marshal.GetLastWin32Error()); }
    public static uint Run(string exe, string arguments, ulong bytes, uint timeoutMs) {
        var job = CreateJobObject(IntPtr.Zero, null);
        Require(job != IntPtr.Zero);
        var process = new ProcessInfo();
        bool assigned = false;
        try {
            var limits = new Extended();
            limits.Limits.Flags = 0x100 | 0x2000;
            limits.ProcessMemory = new UIntPtr(bytes);
            uint limitSize = (uint)Marshal.SizeOf(typeof(Extended));
            Require(SetInformationJobObject(job, 9, ref limits, limitSize));
            var startup = new Startup { Size = (uint)Marshal.SizeOf(typeof(Startup)) };
            Require(CreateProcess(exe, new StringBuilder("\"" + exe + "\" " + arguments), IntPtr.Zero, IntPtr.Zero, true, 4, IntPtr.Zero, null, ref startup, out process));
            Require(AssignProcessToJobObject(job, process.Process));
            assigned = true;
            Require(ResumeThread(process.Thread) != uint.MaxValue);
            if (WaitForSingleObject(process.Process, timeoutMs) != 0) throw new InvalidOperationException("benchmark did not exit before its deadline");
            uint code;
            Require(GetExitCodeProcess(process.Process, out code));
            Require(QueryInformationJobObject(job, 9, out limits, limitSize, IntPtr.Zero));
            Console.WriteLine("memory_limit={0},peak_process_commit={1},exit={2}", limits.ProcessMemory.ToUInt64(), limits.PeakProcessMemory.ToUInt64(), code);
            return code;
        } finally {
            if (process.Process != IntPtr.Zero && !assigned) TerminateProcess(process.Process, 1);
            if (process.Thread != IntPtr.Zero) CloseHandle(process.Thread);
            if (process.Process != IntPtr.Zero) CloseHandle(process.Process);
            CloseHandle(job);
        }
    }
}

// Used only for SCM Agent caches registered by the disposable Gate 4 harness.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using Microsoft.Win32.SafeHandles;

public static class Gate4CacheAccess
{
    private const uint ReadAttributes = 0x80, ReadControl = 0x20000, WriteDac = 0x40000;
    private const uint Directory = 0x10, ReparsePoint = 0x400;
    private const uint Dacl = 4, ProtectedDacl = 0x80000000;
    private static readonly SecurityIdentifier SystemSid = new SecurityIdentifier(WellKnownSidType.LocalSystemSid, null);
    private static readonly SecurityIdentifier AdminSid = new SecurityIdentifier(WellKnownSidType.BuiltinAdministratorsSid, null);

    public static bool IsSystemOnly(string path)
    {
        using (new Privilege("SeBackupPrivilege"))
        using (var handle = Open(path, ReadControl | ReadAttributes, true))
            return IsSystemOnly(handle);
    }

    public static void RestoreCleanupAccess(string path)
    {
        using (new Privilege("SeBackupPrivilege"))
        using (new Privilege("SeRestorePrivilege"))
        {
            using (var root = Open(path, ReadControl | ReadAttributes, true))
                if (!IsSystemOnly(root))
                    throw new InvalidOperationException("Cache DACL changed before recovery.");

            // Prove the entire cache is plain before any DACL change. Children
            // come first so an interrupted cleanup leaves the root protected.
            var entries = new List<SafeFileHandle>();
            try
            {
                Collect(new DirectoryInfo(path), entries);
                var acl = new RawAcl(GenericAcl.AclRevision, 2);
                int fullControl = (int)FileSystemRights.FullControl;
                acl.InsertAce(0, new CommonAce(AceFlags.None, AceQualifier.AccessAllowed, fullControl, SystemSid, false, null));
                acl.InsertAce(1, new CommonAce(AceFlags.None, AceQualifier.AccessAllowed, fullControl, AdminSid, false, null));
                byte[] bytes = new byte[acl.BinaryLength];
                acl.GetBinaryForm(bytes, 0);
                foreach (var handle in entries)
                {
                    // No inheritable ACEs: changing an entry never grants access
                    // to children implicitly. The handle was opened no-follow.
                    uint result = SetSecurityInfo(handle, 1, Dacl | ProtectedDacl, IntPtr.Zero, IntPtr.Zero, bytes, IntPtr.Zero);
                    if (result != 0) throw new Win32Exception((int)result);
                }
            }
            finally { foreach (var handle in entries) handle.Dispose(); }
        }
    }

    private static void Collect(FileSystemInfo entry, List<SafeFileHandle> entries)
    {
        var directory = entry as DirectoryInfo;
        // SetSecurityInfo also reads the current security descriptor.
        var handle = Open(entry.FullName, ReadControl | ReadAttributes | WriteDac, directory != null);
        try
        {
            // The .NET Windows enumerator opens directories with backup intent.
            if (directory != null)
                foreach (var child in directory.EnumerateFileSystemInfos())
                    Collect(child, entries);
            entries.Add(handle);
        }
        catch { handle.Dispose(); throw; }
    }

    private static SafeFileHandle Open(string path, uint access, bool directory)
    {
        const uint openExisting = 3, backupSemantics = 0x02000000, openReparsePoint = 0x00200000;
        // Do not share deletion while this entry is inspected or changed.
        var handle = CreateFileW(path, access, 3, IntPtr.Zero, openExisting, backupSemantics | openReparsePoint, IntPtr.Zero);
        try
        {
            if (handle.IsInvalid || !GetFileInformationByHandle(handle, out var info))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if ((info.Attributes & ReparsePoint) != 0 || ((info.Attributes & Directory) != 0) != directory ||
                (!directory && info.Links != 1))
                throw new InvalidOperationException("Unexpected cache file type or link.");
            return handle;
        }
        catch { handle.Dispose(); throw; }
    }

    private static bool IsSystemOnly(SafeFileHandle handle)
    {
        uint result = GetSecurityInfo(handle, 1, Dacl, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out var descriptor);
        if (result != 0) throw new Win32Exception((int)result);
        try
        {
            var bytes = new byte[checked((int)GetSecurityDescriptorLength(descriptor))];
            Marshal.Copy(descriptor, bytes, 0, bytes.Length);
            var sd = new RawSecurityDescriptor(bytes, 0);
            var acl = sd.DiscretionaryAcl;
            if ((sd.ControlFlags & ControlFlags.DiscretionaryAclProtected) == 0 || acl == null || acl.Count == 0)
                return false;
            foreach (GenericAce entry in acl)
                if (!(entry is CommonAce ace) || ace.AceQualifier != AceQualifier.AccessAllowed ||
                    !ace.SecurityIdentifier.Equals(SystemSid))
                    return false;
            return true;
        }
        finally { LocalFree(descriptor); }
    }

    private sealed class Privilege : IDisposable
    {
        private readonly SafeFileHandle token;
        private TokenPrivileges previous;

        public Privilege(string name)
        {
            if (!OpenProcessToken(new IntPtr(-1), 0x28, out token))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            try
            {
                if (!LookupPrivilegeValueW(null, name, out var luid))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                var requested = new TokenPrivileges { Count = 1, Luid = luid, Attributes = 2 };
                bool adjusted = AdjustTokenPrivileges(token, false, ref requested, Marshal.SizeOf<TokenPrivileges>(), out previous, out _);
                int error = Marshal.GetLastWin32Error();
                if (!adjusted || error != 0) throw new Win32Exception(error);
            }
            catch { token.Dispose(); throw; }
        }

        public void Dispose()
        {
            try
            {
                if (!AdjustTokenPrivileges(token, false, ref previous, 0, IntPtr.Zero, IntPtr.Zero))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            finally { token.Dispose(); }
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Luid { public uint Low; public int High; }
    [StructLayout(LayoutKind.Sequential)]
    private struct TokenPrivileges { public uint Count; public Luid Luid; public uint Attributes; }
    [StructLayout(LayoutKind.Sequential)]
    private struct FileInformation
    {
        public uint Attributes, CreatedLow, CreatedHigh, AccessLow, AccessHigh, ModifiedLow, ModifiedHigh;
        public uint Serial, SizeHigh, SizeLow, Links, IndexHigh, IndexLow;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security, uint mode, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandle(SafeFileHandle handle, out FileInformation info);
    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr pointer);
    [DllImport("advapi32.dll")]
    private static extern uint GetSecurityInfo(SafeFileHandle handle, uint type, uint flags, IntPtr owner, IntPtr group, IntPtr dacl, IntPtr sacl, out IntPtr descriptor);
    [DllImport("advapi32.dll")]
    private static extern uint GetSecurityDescriptorLength(IntPtr descriptor);
    [DllImport("advapi32.dll")]
    private static extern uint SetSecurityInfo(SafeFileHandle handle, uint type, uint flags, IntPtr owner, IntPtr group, byte[] dacl, IntPtr sacl);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint access, out SafeFileHandle token);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool LookupPrivilegeValueW(string system, string name, out Luid luid);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool AdjustTokenPrivileges(SafeFileHandle token, bool disableAll, ref TokenPrivileges state, int size, out TokenPrivileges previous, out int length);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool AdjustTokenPrivileges(SafeFileHandle token, bool disableAll, ref TokenPrivileges state, int size, IntPtr previous, IntPtr length);
}

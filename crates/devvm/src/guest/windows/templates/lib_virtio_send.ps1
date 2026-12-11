$bytes = [System.Text.Encoding]::UTF8.GetBytes("`n" + $line + "`n")
        if ('Devvm.Serial' -as [type]) {
            [Devvm.Serial]::Write(@@SERIAL_DEVICE@@, $bytes)
        } else {
            if (-not ('DevvmSerial.Native' -as [type])) {
                Add-Type -Namespace DevvmSerial -Name Native -MemberDefinition '[DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] public static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr attributes, uint disposition, uint flags, IntPtr template);'
            }
            # GENERIC_WRITE, no sharing, OPEN_EXISTING.
            $handle = [DevvmSerial.Native]::CreateFileW(@@SERIAL_DEVICE@@, 0x40000000, 0, [IntPtr]::Zero, 3, 0, [IntPtr]::Zero)
            if ($handle.IsInvalid) { throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error()) }
            $com = $null
            try {
                $com = [System.IO.FileStream]::new($handle, [System.IO.FileAccess]::Write)
                $com.Write($bytes, 0, $bytes.Length)
            } finally {
                if ($com) { $com.Close() } else { $handle.Dispose() }
            }
        }

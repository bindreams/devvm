
    // Serial: writes bytes to a device that .NET does not open by name, such as a virtio-serial port.
    public static class Serial
    {
        public static void Write(string path, byte[] bytes)
        {
            SafeFileHandle handle = new SafeFileHandle(Native.CreateFileW(path, Native.GenericWrite, 0, IntPtr.Zero,
                Native.OpenExisting, 0, IntPtr.Zero), true);
            if (handle.IsInvalid) throw Native.Fail("CreateFile of " + path);
            using (handle)
            using (FileStream stream = new FileStream(handle, FileAccess.Write))
            {
                stream.Write(bytes, 0, bytes.Length);
            }
        }
    }

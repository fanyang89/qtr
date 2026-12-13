// Minimal Linux init for the optional x86_64 QEMU guest test.
use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileExt;

unsafe extern "C" {
    fn mount(
        source: *const i8,
        target: *const i8,
        kind: *const i8,
        flags: usize,
        data: *const u8,
    ) -> i32;
    fn reboot(command: i32) -> i32;
}

fn main() {
    fs::create_dir_all("/dev").unwrap();
    // SAFETY: All strings are NUL-terminated and devtmpfs takes no mount data.
    let rc = unsafe {
        mount(
            c"devtmpfs".as_ptr(),
            c"/dev".as_ptr(),
            c"devtmpfs".as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0);
    let disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/vda")
        .unwrap();
    let mut data = [0; 1024];
    disk.read_exact_at(&mut data, 3584).unwrap();
    assert_eq!(data, [0x42; 1024]);
    disk.write_all_at(&[0x44; 512], 1 << 20).unwrap();
    disk.sync_all().unwrap();
    println!("QTR_GUEST_SNAPSHOT_READY");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "resume");
    disk.write_all_at(&[0x45; 512], 1 << 20).unwrap();
    disk.sync_all().unwrap();
    println!("QTR_GUEST_VDA_OK");
    // SAFETY: Linux RB_POWER_OFF, executed only by the guest init.
    unsafe { reboot(0x4321fedc) };
    panic!("guest poweroff failed");
}

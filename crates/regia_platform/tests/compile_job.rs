// SPDX-License-Identifier: MPL-2.0
//! Verify the OS ceiling from inside a Windows job with both commit limits enabled.

#![cfg(windows)]

#[test]
fn windows_job_memory_ceiling() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    const CHILD: &str = "REGIA_TEST_COMPILE_JOB_CHILD";
    let Ok(binding) = std::env::var(CHILD) else {
        for binding in ["process", "job"] {
            let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", "windows_job_memory_ceiling", "--nocapture"])
                .env(CHILD, binding)
                .status()
                .expect("start isolated test process");
            assert!(child.success(), "{binding} limit");
        }
        return;
    };
    let process_mib = if binding == "process" { 2048 } else { 3072 };
    let parent_limit = regia_platform::process_memory_limit_bytes();
    #[allow(unsafe_code)]
    // SAFETY: the job is unnamed, without inheritable handles. The limit information has the
    // correct layout and byte count. Only the isolated child joins the job.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        assert!(!job.is_null());
        let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                LimitFlags: JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_PROCESS_MEMORY,
                ..Default::default()
            },
            JobMemoryLimit: 2500 << 20,
            ProcessMemoryLimit: process_mib << 20,
            ..Default::default()
        };
        assert_ne!(
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of_val(&info) as u32
            ),
            0
        );
        assert_ne!(AssignProcessToJobObject(job, GetCurrentProcess()), 0);
        let measured = regia_platform::process_memory_limit_bytes();
        eprintln!("job 2500 MiB, process {process_mib} MiB, measured {measured:?} bytes");
        let expected = (process_mib.min(2500) as u64) << 20;
        assert_eq!(measured, Some(parent_limit.unwrap_or(u64::MAX).min(expected)));
        assert_ne!(CloseHandle(job), 0);
    }
}

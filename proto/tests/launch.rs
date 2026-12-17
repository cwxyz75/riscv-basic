/// QDEF1: the job the launcher makes for a program has no limit of its own but the processes its request names, and may make no job. (A launched
/// program holds no handle to any job, so the refusal is not something it can try: the record is what pins it.)
#[test]
fn a_launched_program_may_not_make_a_job() {
    use proto::launch::program_limits;
    const N: u64 = u64::MAX;
    assert_eq!(
        program_limits(0),
        ([N, N, N, N, N, N, 0, N], abi::deny::JOB),
        "no count of its own"
    );
    assert_eq!(
        program_limits(7),
        ([7, N, N, N, N, N, 0, N], abi::deny::JOB),
        "the request's processes, and nothing else"
    );
    assert_eq!(program_limits(u16::MAX).0[0], 65535);
    assert_eq!(abi::deny::JOB, 2, "the bit the kernel checks at job_create");
}

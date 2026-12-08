//! The root job's one object (JBO1, OD336 (1)): made once, at boot, with a counted reference the kernel never releases (as `JobId::ROOT`'s use of its
//! record is permanent), and a new handle to it for each program the kernel starts (`kernel::user::Roots::make`). Every handle to the root job names
//! this one object, as every handle to any job names that job's one object.

use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Kobjs, Quota};
use kcore::job::{JobId, JobsAt, Payer};
use kcore::object::ObjId;

/// Make the root job's object (boot, once; the kernel keeps it in `UserState::root_job`): charged to the root job (it is its own, and its policy covers
/// nothing the kernel makes for itself), named by the root's head, and held by the reference this returns, which the caller keeps for good. A second
/// call is refused (BAD_STATE: the root job has its object).
pub fn make_root_job(objs: &mut Kobjs, jobs: &mut dyn JobsAt) -> Result<ObjId, Status> {
    ipc::job_object_make(
        objs,
        JobId::ROOT,
        &mut Quota::new(jobs, Payer::unpoliced(JobId::ROOT)),
    )
}

/// A new handle in `table` (the kernel's own, for a program's startup message) to the root job's object `root`, carrying `rights` (the kernel gives
/// `Rights::JOB`): `root`'s reference count rises by one and nothing is made, so two calls give two handles to one object (equal koids). The kernel's
/// permanent reference keeps the object alive. QUOTA when the table is full, NO_MEMORY when its room cannot be made; nothing changes on an error.
pub fn give_root_job(
    objs: &mut Kobjs,
    table: &mut HandleTable,
    heads: &kcore::jobhead::JobHeads,
    root: ObjId,
    rights: Rights,
) -> Result<Handle, Status> {
    debug_assert_eq!(
        heads.obj(JobId::ROOT),
        Some(root),
        "the root job's one object"
    );
    ipc::job_handle_to(objs, table, heads, JobId::ROOT, rights)
}

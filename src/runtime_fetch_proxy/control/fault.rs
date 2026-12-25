#[derive(Clone)]
pub(in crate::runtime_fetch_proxy) enum SessionFault {
    Panic,
    Uncategorized,
    Pending,
}

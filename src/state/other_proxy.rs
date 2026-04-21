/// Another proxy instance in the network (used for rejection messages).
#[derive(Debug, Clone)]
pub struct OtherProxy {
    pub proxy_id: String,
    pub address: String,
}

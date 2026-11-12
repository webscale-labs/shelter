#[treat::rpc]
pub fn greeting() -> String {
    "Hello from Shelter's Rust server!!!".to_owned()
}

#[treat::rpc(browser)]
pub async fn count_up(count: i32) -> i32 {
    count + 1
}
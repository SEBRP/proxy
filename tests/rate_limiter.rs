use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use sv_proxy::rate_limiter::RateLimiter;

#[test]
fn rate_limiter_allows_within_limit() {
    let rl = RateLimiter::new(3);
    let ip: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
    assert!(rl.check(ip), "1st attempt should pass");
    assert!(rl.check(ip), "2nd attempt should pass");
    assert!(rl.check(ip), "3rd attempt should pass");
    assert!(!rl.check(ip), "4th attempt should be rejected");
    assert!(!rl.check(ip), "5th attempt should be rejected");
}

#[test]
fn rate_limiter_different_ips_independent() {
    let rl = RateLimiter::new(1);
    let ip_a: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
    let ip_b: IpAddr = Ipv4Addr::new(10, 0, 0, 2).into();
    assert!(rl.check(ip_a));
    assert!(rl.check(ip_b), "Different IP should have its own window");
    assert!(!rl.check(ip_a), "Same IP over limit should be rejected");
    assert!(!rl.check(ip_b), "Same IP over limit should be rejected");
}

#[test]
fn rate_limiter_zero_disables() {
    let rl = RateLimiter::new(0);
    let ip: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
    for _ in 0..100 {
        assert!(rl.check(ip), "limit=0 should always allow");
    }
}

#[test]
fn rate_limiter_cleanup_removes_stale() {
    let rl = RateLimiter::new(3);
    let ip: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
    rl.check(ip);
    assert_eq!(rl.tracked_ips(), 1);
    // Cleanup with zero TTL should remove everything
    rl.cleanup(Duration::from_secs(0));
    assert_eq!(rl.tracked_ips(), 0);
}

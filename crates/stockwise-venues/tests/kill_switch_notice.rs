use rust_decimal::Decimal;
use std::sync::{Arc, Mutex};
use stockwise_bus::{Kind, notice};
use stockwise_types::RiskLimits;
use stockwise_venues::risk::LiveRisk;

#[test]
fn turning_the_kill_switch_on_is_told_once() {
    let told: Arc<Mutex<Vec<Kind>>> = Arc::default();
    let heard = Arc::clone(&told);
    notice::listen(Box::new(move |n| heard.lock().unwrap().push(n.kind)));
    let off = RiskLimits {
        max_order_notional: Decimal::ONE_HUNDRED,
        max_position_weight_pct: Decimal::ONE_HUNDRED,
        max_daily_loss: Decimal::ONE_HUNDRED,
        kill_switch_armed: false,
    };
    let file = Arc::new(Mutex::new(off));
    let read = Arc::clone(&file);
    let mut risk = LiveRisk::new(off, Arc::new(move || Ok(*read.lock().unwrap())));
    risk.refresh();
    assert!(told.lock().unwrap().is_empty());
    file.lock().unwrap().kill_switch_armed = true;
    risk.refresh();
    risk.refresh();
    assert_eq!(*told.lock().unwrap(), [Kind::KillSwitch]);
}

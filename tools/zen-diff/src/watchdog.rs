use serde_json::json;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Watchdog;

struct Current {
    case: String,
    mode: String,
    since: Instant,
}

impl Watchdog {
    fn current() -> &'static Mutex<Option<Current>> {
        static CURRENT: Mutex<Option<Current>> = Mutex::new(None);
        &CURRENT
    }

    pub fn start(limit: Duration) {
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(200));
            let Ok(current) = Self::current().lock() else {
                continue;
            };
            let Some(current) = current.as_ref() else {
                continue;
            };
            if current.since.elapsed() > limit {
                let report = json!({
                    "case": current.case,
                    "status": "timeout",
                    "mode": current.mode,
                    "notes": [format!("mode {} ran longer than {}s", current.mode, limit.as_secs())],
                });
                println!("{report:#}");
                std::process::exit(crate::report::Status::Timeout.code());
            }
        });
    }

    pub fn case(name: &str) {
        if let Ok(mut current) = Self::current().lock() {
            *current = Some(Current {
                case: name.to_string(),
                mode: "load".into(),
                since: Instant::now(),
            });
        }
    }

    pub fn enter(mode: &str) {
        if let Ok(mut current) = Self::current().lock() {
            if let Some(current) = current.as_mut() {
                current.mode = mode.to_string();
                current.since = Instant::now();
            }
        }
    }
}

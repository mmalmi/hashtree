use super::*;
use fips_core::Identity;
use serde_json::Value;

#[test]
fn shared_vectors() {
    let vectors: Vec<Value> = serde_json::from_str(include_str!("vectors.json")).unwrap();
    for case in vectors {
        let mut l = SharingLimits::default();
        for (k, v) in case["options"].as_object().unwrap() {
            let n = v.as_u64().unwrap();
            match k.as_str() {
                "freeTotalBurst" => l.free_total_burst = n,
                "freeDailyBytes" => l.free_daily_bytes = n,
                "bytesPerSecond" => l.bytes_per_second = n,
                "packetsPerSecond" => l.packets_per_second = n,
                "freePeerRate" => l.free_peer_rate = n,
                "freeTotalRate" => l.free_total_rate = n,
                _ => panic!("unknown option {k}"),
            }
        }
        let sharing = PeerSharing::new(l);
        let mut state = sharing.ledger.lock().unwrap();
        for row in case["steps"].as_array().unwrap() {
            let now = row[0].as_u64().unwrap();
            let id = NodeAddr::from_bytes([row[2].as_str().unwrap().as_bytes()[0]; 16]);
            let n = row[3].as_u64().unwrap();
            let a = state.account(id, now, &l).unwrap();
            match row[1].as_str().unwrap() {
                "earn" => a.earned += n,
                "credit" => a.credit = n,
                "balance" => assert_eq!(a.credit + a.earned, n),
                "send" => assert_eq!(
                    state.reserve(id, n, false, now, &l).is_ok(),
                    row[4] == 1,
                    "{} {row}",
                    case["name"]
                ),
                op => panic!("unexpected {op}"),
            }
        }
    }
}

#[test]
fn native_and_application_share_verified_ingress_credit() {
    let sharing = PeerSharing::new(SharingLimits {
        free_daily_bytes: 0,
        ..Default::default()
    });
    let ingress = Identity::generate();
    let source = NodeAddr::from_bytes([1; 16]);
    let req = ForwardingRequest {
        ingress: fips_core::PeerIdentity::from_pubkey_full(ingress.pubkey_full()),
        source,
        destination: NodeAddr::from_bytes([2; 16]),
        next_hop: NodeAddr::from_bytes([3; 16]),
        session_payload: &[0; 100],
    };
    sharing.record_contribution(source, 1000);
    assert!(sharing.admit(&req).is_none());
    let id = *ingress.node_addr();
    sharing.record_contribution(id, 50);
    sharing.set_credit(id, 150);
    sharing.reserve(id, 100, false).unwrap();
    sharing.set_paused(true);
    assert!(sharing.admit(&req).is_none());
    sharing.set_paused(false);
    assert_eq!(
        sharing.admit_classified(&req).unwrap().class,
        ForwardingClass::Normal
    );
    assert!(sharing.admit(&req).is_none());
    assert_eq!(sharing.balance(source), 1000);
}

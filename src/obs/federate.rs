//! Reads across the servers of a replicated control plane.
//!
//! Each server stores what the node agents connected to it send, so its
//! store holds only those nodes. A query asks the other servers for their
//! series (`POST /apis/server.litek8s.dev/v1/obs/select`) and merges them
//! with its own. Object state (`job="kube-state-metrics"`) is collected
//! from the replicated store by every server: only the local copy counts.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use hyper::body::Bytes;
use hyper::{Method, StatusCode};
use serde::{Deserialize, Serialize};

use super::promql::eval::Source;
use super::tsdb::{Db, Labels, MatchOp, Matcher, SeriesData};
use crate::kube::ha::Cluster;
use crate::kube::ha::net::PREFIX;

pub const SELECT_PATH: &str = "/obs/select";

const KUBE_STATE_JOB: &str = "kube-state-metrics";
const TIMEOUT: Duration = Duration::from_secs(5);
/// How long a server that did not answer is left out of queries, and how
/// often a server that keeps failing is logged.
const BACKOFF: Duration = Duration::from_secs(15);

#[derive(Debug, Serialize, Deserialize)]
pub struct SelectRequest {
    /// (label, `=` `!=` `=~` `!~`, value)
    pub matchers: Vec<(String, String, String)>,
    pub mint: i64,
    pub maxt: i64,
    pub max_res: i64,
}

/// Values travel as `f64::to_bits`: staleness markers are NaNs, which JSON
/// cannot carry.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SelectAnswer {
    pub res: i64,
    pub series: Vec<(Labels, Vec<(i64, u64)>)>,
}

fn op_str(op: &MatchOp) -> &'static str {
    match op {
        MatchOp::Eq => "=",
        MatchOp::Ne => "!=",
        MatchOp::Re => "=~",
        MatchOp::Nre => "!~",
    }
}

fn parse_op(s: &str) -> Result<MatchOp> {
    Ok(match s {
        "=" => MatchOp::Eq,
        "!=" => MatchOp::Ne,
        "=~" => MatchOp::Re,
        "!~" => MatchOp::Nre,
        _ => bail!("unknown match operator {s:?}"),
    })
}

/// A peer's side of [`SELECT_PATH`]: its own series only.
pub fn select_local(db: &Db, req: &SelectRequest) -> Result<SelectAnswer> {
    let mut matchers = req.matchers.iter().map(|(n, op, v)| Matcher::new(n, parse_op(op)?, v)).collect::<Result<Vec<_>>>()?;
    matchers.push(Matcher::new("job", MatchOp::Ne, KUBE_STATE_JOB)?);
    let (series, res) = db.fetch(&matchers, req.mint, req.maxt, req.max_res)?;
    Ok(SelectAnswer { res, series: series.into_iter().map(|s| (s.labels, s.samples.into_iter().map(|(t, v)| (t, v.to_bits())).collect())).collect() })
}

/// The servers that failed lately: when, and whether they did not answer
/// at all. Only those are left out, so queries do not wait for them; one
/// that answers with an error (its store not open yet, while it starts)
/// answers fast and is asked again.
#[derive(Default)]
pub struct Backoff(Mutex<HashMap<String, (Instant, bool)>>);

impl Backoff {
    fn skip(&self, addr: &str) -> bool {
        self.0.lock().unwrap().get(addr).is_some_and(|(t, unreachable)| *unreachable && t.elapsed() < BACKOFF)
    }

    fn failed(&self, addr: &str, unreachable: bool, e: impl std::fmt::Display) {
        let mut m = self.0.lock().unwrap();
        let logged = m.get(addr).is_some_and(|(t, _)| t.elapsed() < BACKOFF);
        if !logged {
            if unreachable {
                eprintln!("obs: metrics of the server at {addr} left out for {}s: {e}", BACKOFF.as_secs());
            } else {
                eprintln!("obs: the server at {addr} cannot give its metrics: {e}");
            }
        }
        if unreachable || !logged {
            m.insert(addr.to_string(), (Instant::now(), unreachable));
        }
    }

    fn answered(&self, addr: &str) {
        self.0.lock().unwrap().remove(addr);
    }
}

/// The local store, plus the other servers' when replicated.
pub struct Federated<'a> {
    pub db: &'a Db,
    pub cluster: Option<Arc<Cluster>>,
    pub backoff: &'a Backoff,
}

impl Federated<'_> {
    fn ask_peers(&self, cluster: &Arc<Cluster>, req: &SelectRequest) -> Vec<SelectAnswer> {
        let addrs: Vec<String> = cluster.peer_addrs().into_iter().filter(|a| !self.backoff.skip(a)).collect();
        if addrs.is_empty() {
            return Vec::new();
        }
        let payload = match serde_json::to_vec(req) {
            Ok(p) => Bytes::from(p),
            Err(_) => return Vec::new(),
        };
        let c = cluster.clone();
        let results = crate::kube::ha::wait_for(cluster.stopping(), async move {
            let path = format!("{PREFIX}{SELECT_PATH}");
            let calls = addrs.into_iter().map(|addr| {
                let (c, payload, path) = (c.clone(), payload.clone(), path.clone());
                async move {
                    let r = c.peers.call(&addr, Method::POST, &path, payload, TIMEOUT).await;
                    (addr, r)
                }
            });
            futures_util::future::join_all(calls).await
        })
        .unwrap_or_default();
        let mut out = Vec::new();
        for (addr, r) in results {
            match r {
                Ok((StatusCode::OK, bytes)) => match serde_json::from_slice::<SelectAnswer>(&bytes) {
                    Ok(a) => {
                        self.backoff.answered(&addr);
                        out.push(a);
                    }
                    Err(e) => self.backoff.failed(&addr, false, format!("bad answer: {e}")),
                },
                Ok((code, bytes)) => self.backoff.failed(&addr, false, format!("{code}: {}", String::from_utf8_lossy(&bytes).chars().take(200).collect::<String>())),
                Err(e) => self.backoff.failed(&addr, true, format!("{e:#}")),
            }
        }
        out
    }
}

impl Source for Federated<'_> {
    fn fetch(&self, matchers: &[Matcher], mint: i64, maxt: i64, max_res: i64) -> Result<(Vec<SeriesData>, i64)> {
        let (local, res) = self.db.fetch(matchers, mint, maxt, max_res)?;
        let Some(cluster) = &self.cluster else { return Ok((local, res)) };
        let req = SelectRequest { matchers: matchers.iter().map(|m| (m.name.clone(), op_str(&m.op).to_string(), m.value.clone())).collect(), mint, maxt, max_res };
        let answers = self.ask_peers(cluster, &req);
        if answers.is_empty() {
            return Ok((local, res));
        }
        Ok(merge(local, res, answers))
    }
}

/// Series of the same labels from several servers (a node agent that moved
/// to another server) become one; on equal timestamps the local sample wins.
fn merge(local: Vec<SeriesData>, res: i64, answers: Vec<SelectAnswer>) -> (Vec<SeriesData>, i64) {
    let mut res = res;
    let mut by_labels: BTreeMap<Labels, Vec<(i64, f64)>> = BTreeMap::new();
    let mut add = |mut labels: Labels, samples: Vec<(i64, f64)>| {
        labels.sort();
        by_labels.entry(labels).or_default().extend(samples);
    };
    for s in local {
        add(s.labels, s.samples);
    }
    for a in answers {
        res = res.max(a.res);
        for (labels, samples) in a.series {
            add(labels, samples.into_iter().map(|(t, v)| (t, f64::from_bits(v))).collect());
        }
    }
    let series = by_labels
        .into_iter()
        .map(|(labels, mut samples)| {
            samples.sort_by_key(|(t, _)| *t);
            samples.dedup_by_key(|(t, _)| *t);
            SeriesData { labels, samples }
        })
        .collect();
    (series, res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::tsdb::{self, STALE_NAN};

    fn l(pairs: &[(&str, &str)]) -> Labels {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn peers_leave_out_object_state_and_keep_stale_markers() {
        let db = Db::open(tsdb::Config::default()).unwrap();
        let t = tsdb::now_ms();
        db.append("node/n2", t, vec![(l(&[("__name__", "up"), ("job", "kubelet"), ("node", "n2")]), 1.0)]).unwrap();
        db.append("kube-state", t, vec![(l(&[("__name__", "up"), ("job", KUBE_STATE_JOB)]), 1.0)]).unwrap();
        db.end_source("node/n2", t + 1000).unwrap();
        let req = SelectRequest { matchers: vec![("__name__".into(), "=".into(), "up".into())], mint: t - 60_000, maxt: t + 60_000, max_res: 0 };
        let answer: SelectAnswer = serde_json::from_slice(&serde_json::to_vec(&select_local(&db, &req).unwrap()).unwrap()).unwrap();
        assert_eq!(answer.series.len(), 1);
        let (labels, samples) = &answer.series[0];
        assert!(labels.contains(&("node".into(), "n2".into())));
        assert_eq!(samples.last().unwrap().1, STALE_NAN);
    }

    #[test]
    fn only_servers_that_do_not_answer_are_left_out() {
        let b = Backoff::default();
        b.failed("starting:6443", false, "404 Not Found");
        assert!(!b.skip("starting:6443"), "an error answer is fast: ask again");
        b.failed("down:6443", true, "timed out");
        assert!(b.skip("down:6443"));
        b.answered("down:6443");
        assert!(!b.skip("down:6443"));
    }

    #[test]
    fn merge_joins_series_of_equal_labels() {
        let local = vec![SeriesData { labels: l(&[("node", "a"), ("__name__", "x")]), samples: vec![(10, 1.0), (30, 3.0)] }];
        let answers = vec![SelectAnswer {
            res: 60_000,
            series: vec![
                (l(&[("__name__", "x"), ("node", "a")]), vec![(20, 2f64.to_bits()), (30, 9f64.to_bits())]),
                (l(&[("__name__", "x"), ("node", "b")]), vec![(10, 5f64.to_bits())]),
            ],
        }];
        let (series, res) = merge(local, 10_000, answers);
        assert_eq!(res, 60_000);
        assert_eq!(series.len(), 2);
        assert_eq!(series[0].samples, vec![(10, 1.0), (20, 2.0), (30, 3.0)]);
        assert_eq!(series[1].samples, vec![(10, 5.0)]);
    }
}

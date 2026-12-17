use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Cpu {
    pub id: usize,
    pub core: u64,
    pub l3: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct L3 {
    pub id: usize,
    pub kb: u64,
    pub cpus: Vec<usize>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Topo {
    pub model: String,
    pub vendor: String,
    pub family: u32,
    pub model_id: u32,
    pub target_cpu: String,
    pub cpus: Vec<Cpu>,
    pub l3: Vec<L3>,
}

pub fn parse_list(s: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in s.trim().split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                    out.extend(a..=b);
                }
            }
            None => {
                if let Ok(a) = part.trim().parse::<usize>() {
                    out.push(a);
                }
            }
        }
    }
    out
}

pub fn fmt_list(v: &[usize]) -> String {
    let mut s: Vec<usize> = v.to_vec();
    s.sort_unstable();
    s.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let mut j = i;
        while j + 1 < s.len() && s[j + 1] == s[j] + 1 {
            j += 1;
        }
        parts.push(if i == j { s[i].to_string() } else { format!("{}-{}", s[i], s[j]) });
        i = j + 1;
    }
    parts.join(",")
}

pub fn parse_size_kb(s: &str) -> u64 {
    let t = s.trim();
    let (num, mul) = match t.chars().last() {
        Some('K') | Some('k') => (&t[..t.len() - 1], 1),
        Some('M') | Some('m') => (&t[..t.len() - 1], 1024),
        Some('G') | Some('g') => (&t[..t.len() - 1], 1024 * 1024),
        _ => (t, 1),
    };
    num.trim().parse::<u64>().unwrap_or(0) * mul
}

pub fn zen_target(vendor: &str, family: u32, model: u32) -> &'static str {
    if vendor != "AuthenticAMD" {
        return "x86-64-v2";
    }
    match family {
        0x17 if model <= 0x2f => "znver1",
        0x17 => "znver2",
        0x19 if matches!(model, 0x10..=0x1f | 0x60..=0x7f | 0xa0..=0xaf) => "znver4",
        0x19 => "znver3",
        0x1a => "znver5",
        _ => "x86-64-v3",
    }
}

fn cpuinfo_field(cpuinfo: &str, name: &str) -> Option<String> {
    cpuinfo.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == name).then(|| v.trim().to_string())
    })
}

pub fn build(read: &dyn Fn(&str) -> Option<String>, cpuinfo: &str) -> Result<Topo, String> {
    let online = parse_list(&read("online").ok_or("no online cpu list")?);
    if online.is_empty() {
        return Err("empty online cpu list".into());
    }
    let mut domain_ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut l3: Vec<L3> = Vec::new();
    let mut cpus = Vec::new();
    for &c in &online {
        let pkg = read(&format!("cpu{c}/topology/physical_package_id")).and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0);
        let core = read(&format!("cpu{c}/topology/core_id")).and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(c as u64);
        let group = read(&format!("cpu{c}/cache/index3/shared_cpu_list")).map(|s| s.trim().to_string()).unwrap_or_else(|| "all".into());
        let next = domain_ids.len();
        let id = *domain_ids.entry(group).or_insert(next);
        if id == l3.len() {
            let kb = read(&format!("cpu{c}/cache/index3/size")).map(|s| parse_size_kb(&s)).unwrap_or(0);
            l3.push(L3 { id, kb, cpus: Vec::new() });
        }
        l3[id].cpus.push(c);
        cpus.push(Cpu { id: c, core: pkg * 1_000_000 + core, l3: id });
    }
    let vendor = cpuinfo_field(cpuinfo, "vendor_id").unwrap_or_default();
    let family = cpuinfo_field(cpuinfo, "cpu family").and_then(|s| s.parse().ok()).unwrap_or(0);
    let model_id = cpuinfo_field(cpuinfo, "model").and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok(Topo {
        model: cpuinfo_field(cpuinfo, "model name").unwrap_or_default(),
        target_cpu: zen_target(&vendor, family, model_id).to_string(),
        vendor,
        family,
        model_id,
        cpus,
        l3,
    })
}

#[cfg(unix)]
pub fn detect() -> Result<Topo, String> {
    let read = |p: &str| std::fs::read_to_string(format!("/sys/devices/system/cpu/{p}")).ok();
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").map_err(|e| e.to_string())?;
    build(&read, &cpuinfo)
}

pub fn alloc(t: &Topo, load: &mut [u32], threads: usize, prefer_big: bool) -> Option<usize> {
    if t.l3.len() < 2 {
        return None;
    }
    let d = t
        .l3
        .iter()
        .filter(|d| d.cpus.len() >= threads.max(1) * 2 && d.id < load.len())
        .min_by(|a, b| {
            load[a.id]
                .cmp(&load[b.id])
                .then_with(|| if prefer_big { b.kb.cmp(&a.kb) } else { a.kb.cmp(&b.kb) })
                .then_with(|| a.id.cmp(&b.id))
        })?;
    load[d.id] += 1;
    Some(d.id)
}

pub fn release(load: &mut [u32], domain: Option<usize>) {
    if let Some(l) = domain.and_then(|d| load.get_mut(d)) {
        *l = l.saturating_sub(1);
    }
}

pub fn cpus_of(t: &Topo, domain: Option<usize>) -> String {
    domain.and_then(|d| t.l3.get(d)).map(|d| fmt_list(&d.cpus)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_ccd() -> Topo {
        let mut cpus = Vec::new();
        let mut l3 = vec![L3 { id: 0, kb: 98304, cpus: vec![] }, L3 { id: 1, kb: 32768, cpus: vec![] }];
        for c in 0..32usize {
            let d = if c < 16 { 0 } else { 1 };
            cpus.push(Cpu { id: c, core: (c / 2) as u64, l3: d });
            l3[d].cpus.push(c);
        }
        Topo { model: "x".into(), vendor: "AuthenticAMD".into(), family: 25, model_id: 97, target_cpu: "znver4".into(), cpus, l3 }
    }

    #[test]
    fn lists_round_trip() {
        assert_eq!(parse_list("0-3,8,10-11\n"), vec![0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(fmt_list(&[0, 1, 2, 3, 8, 10, 11]), "0-3,8,10-11");
        assert_eq!(fmt_list(&[]), "");
        assert_eq!(fmt_list(&[5, 5, 4]), "4-5");
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_size_kb("98304K\n"), 98304);
        assert_eq!(parse_size_kb("96M"), 98304);
        assert_eq!(parse_size_kb("1G"), 1048576);
        assert_eq!(parse_size_kb("junk"), 0);
    }

    #[test]
    fn zen_targets() {
        assert_eq!(zen_target("AuthenticAMD", 25, 97), "znver4");
        assert_eq!(zen_target("AuthenticAMD", 25, 33), "znver3");
        assert_eq!(zen_target("AuthenticAMD", 23, 113), "znver2");
        assert_eq!(zen_target("AuthenticAMD", 23, 1), "znver1");
        assert_eq!(zen_target("AuthenticAMD", 26, 68), "znver5");
        assert_eq!(zen_target("GenuineIntel", 6, 151), "x86-64-v2");
    }

    fn one_ccd() -> Topo {
        let mut t = two_ccd();
        t.l3 = vec![L3 { id: 0, kb: 98304, cpus: (0..32).collect() }];
        for c in t.cpus.iter_mut() {
            c.l3 = 0;
        }
        t
    }

    #[test]
    fn single_cache_domain_is_never_pinned() {
        let t = one_ccd();
        let mut load = vec![0u32; 1];
        assert_eq!(alloc(&t, &mut load, 8, true), None);
        assert_eq!(load, vec![0]);
    }

    #[test]
    fn heavy_job_gets_big_cache_domain_then_balances() {
        let t = two_ccd();
        let mut load = vec![0u32; 2];
        assert_eq!(alloc(&t, &mut load, 8, true), Some(0));
        assert_eq!(alloc(&t, &mut load, 8, false), Some(1));
        assert_eq!(alloc(&t, &mut load, 8, true), Some(0));
        assert_eq!(alloc(&t, &mut load, 8, true), Some(1));
        assert_eq!(load, vec![2, 2]);
    }

    #[test]
    fn light_job_prefers_small_cache_when_idle() {
        let t = two_ccd();
        let mut load = vec![0u32; 2];
        assert_eq!(alloc(&t, &mut load, 2, false), Some(1));
    }

    #[test]
    fn job_larger_than_half_a_domain_is_not_pinned() {
        let t = two_ccd();
        let mut load = vec![0u32; 2];
        assert_eq!(alloc(&t, &mut load, 9, true), None);
        assert_eq!(alloc(&t, &mut load, 8, true), Some(0));
    }

    #[test]
    fn release_restores_capacity() {
        let t = two_ccd();
        let mut load = vec![0u32; 2];
        let a = alloc(&t, &mut load, 8, true);
        release(&mut load, a);
        assert_eq!(load, vec![0, 0]);
        release(&mut load, a);
        release(&mut load, None);
        assert_eq!(load, vec![0, 0]);
        assert_eq!(alloc(&t, &mut load, 8, true), a);
    }

    #[test]
    fn cpu_list_covers_whole_domain() {
        let t = two_ccd();
        assert_eq!(cpus_of(&t, Some(1)), "16-31");
        assert_eq!(cpus_of(&t, None), "");
        assert_eq!(cpus_of(&t, Some(9)), "");
    }

    #[test]
    fn build_from_sysfs_like_input() {
        let read = |p: &str| -> Option<String> {
            match p {
                "online" => Some("0-3".into()),
                p if p.ends_with("physical_package_id") => Some("0".into()),
                p if p.ends_with("core_id") => {
                    let n: usize = p.trim_start_matches("cpu").split('/').next().unwrap().parse().unwrap();
                    Some((n / 2).to_string())
                }
                p if p.ends_with("shared_cpu_list") => Some("0-3".into()),
                p if p.ends_with("index3/size") => Some("98304K".into()),
                _ => None,
            }
        };
        let info = "vendor_id\t: AuthenticAMD\ncpu family\t: 25\nmodel\t\t: 97\nmodel name\t: AMD Ryzen 7 7800X3D 8-Core Processor\n";
        let t = build(&read, info).unwrap();
        assert_eq!(t.target_cpu, "znver4");
        assert_eq!(t.l3.len(), 1);
        assert_eq!(t.l3[0].kb, 98304);
        assert_eq!(t.cpus.len(), 4);
        assert_eq!(t.cpus[0].core, t.cpus[1].core);
        assert_ne!(t.cpus[1].core, t.cpus[2].core);
    }

    #[test]
    fn build_without_cache_info_uses_one_domain() {
        let read = |p: &str| -> Option<String> { (p == "online").then(|| "0-1".to_string()) };
        let t = build(&read, "").unwrap();
        assert_eq!(t.l3.len(), 1);
        assert_eq!(t.l3[0].cpus, vec![0, 1]);
    }
}

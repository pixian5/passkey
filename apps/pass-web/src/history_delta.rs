//! 对原始序列化字节做替换，保留顺序、墓碑和字段时钟，恢复时无需重新序列化旧记录。
//! 每段依次为原文起点、删除长度、新增长度（三个小端 u64）及新增字节。坐标均相对同一个完整恢复点。
use std::collections::HashMap;

const ANCHOR: usize = 32;
const WINDOW: usize = 16 * 1024;

// 在有限窗口中找下一个完全相同的片段，避免批量导入时对全库建立哈希表。
fn resync(old: &[u8], new: &[u8]) -> Option<(usize, usize)> {
    if old.len().min(new.len()) < ANCHOR * 2 {
        return None;
    }
    let mut anchors = HashMap::new();
    for (i, bytes) in old[..old.len().min(WINDOW)].chunks(ANCHOR).enumerate() {
        anchors.entry(bytes).or_insert(i * ANCHOR);
    }
    // 不同账号常含相同字段。选两侧跳过字节之和最小的匹配，避免直接跳到后面相似的记录。
    let mut best = None;
    let mut cost = usize::MAX;
    for (j, bytes) in new[..new.len().min(WINDOW)].windows(ANCHOR).enumerate() {
        if j >= cost {
            break;
        }
        if let Some(&i) = anchors.get(bytes) {
            if i + j < cost {
                cost = i + j;
                best = Some((i, j));
            }
        }
    }
    best
}

pub(super) fn encode(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    let mut patch = Vec::new();
    let suffix = base
        .iter()
        .rev()
        .zip(target.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (mut old, mut new) = (
        &base[..base.len() - suffix],
        &target[..target.len() - suffix],
    );
    // 分段数也有上限，防止大量离散修改造成过多扫描。
    for _ in 0..256 {
        let same = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        old = &old[same..];
        new = &new[same..];
        if old.is_empty() && new.is_empty() {
            return Some(patch);
        }
        let (remove, insert) = resync(old, new).unwrap_or((old.len(), new.len()));
        // 差异达到完整明文的一半时直接写新恢复点。
        if patch.len() + 24 + insert >= target.len() / 2 {
            return None;
        }
        let start = base.len() - suffix - old.len();
        for n in [start, remove, insert] {
            patch.extend_from_slice(&(n as u64).to_le_bytes());
        }
        patch.extend_from_slice(&new[..insert]);
        old = &old[remove..];
        new = &new[insert..];
    }
    None
}

fn number(bytes: &mut &[u8]) -> Option<usize> {
    let value = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
    *bytes = &bytes[8..];
    usize::try_from(value).ok()
}

pub(super) fn apply(base: &[u8], mut patch: &[u8]) -> Option<Vec<u8>> {
    // 只允许向前的不重叠区间，输出不会超过基准与增量长度之和。
    let mut out = Vec::with_capacity(base.len().checked_add(patch.len())?);
    let mut cursor = 0;
    while !patch.is_empty() {
        let start = number(&mut patch)?;
        let remove = number(&mut patch)?;
        let insert = number(&mut patch)?;
        out.extend_from_slice(base.get(cursor..start)?);
        cursor = start.checked_add(remove)?;
        out.extend_from_slice(patch.get(..insert)?);
        patch = &patch[insert..];
    }
    out.extend_from_slice(base.get(cursor..)?);
    Some(out)
}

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

// 大库单条编辑时，大部分内容不变。整块比较后只在边界逐字节定位，编码结果不变。
fn common_edge(a: &[u8], b: &[u8], suffix: bool) -> usize {
    const BLOCK: usize = 256;
    let blocks = if suffix {
        a.rchunks_exact(BLOCK)
            .zip(b.rchunks_exact(BLOCK))
            .take_while(|(x, y)| x == y)
            .count()
    } else {
        a.chunks(BLOCK)
            .zip(b.chunks(BLOCK))
            .take_while(|(x, y)| x.len() == BLOCK && x == y)
            .count()
    };
    let n = blocks * BLOCK;
    n + if suffix {
        a[..a.len() - n]
            .iter()
            .rev()
            .zip(b[..b.len() - n].iter().rev())
            .take_while(|(x, y)| x == y)
            .count()
    } else {
        a[n..]
            .iter()
            .zip(&b[n..])
            .take_while(|(x, y)| x == y)
            .count()
    }
}

pub(super) fn encode(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    let mut patch = Vec::new();
    let suffix = common_edge(base, target, true);
    let (mut old, mut new) = (
        &base[..base.len() - suffix],
        &target[..target.len() - suffix],
    );
    // 分段数也有上限，防止大量离散修改造成过多扫描。
    for _ in 0..256 {
        let same = common_edge(old, new, false);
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

// 预检与恢复共用区间规则。预检只需要基准长度，避免为每份增量重建一次完整大库。
fn visit_ranges(
    base_len: usize,
    mut patch: &[u8],
    mut emit: impl FnMut(std::ops::Range<usize>, &[u8]),
) -> Option<()> {
    let mut cursor = 0;
    while !patch.is_empty() {
        let start = number(&mut patch)?;
        let remove = number(&mut patch)?;
        let insert = number(&mut patch)?;
        let end = start.checked_add(remove)?;
        if start < cursor || end > base_len {
            return None;
        }
        emit(cursor..start, patch.get(..insert)?);
        cursor = end;
        patch = &patch[insert..];
    }
    emit(cursor..base_len, &[]);
    Some(())
}

pub(super) fn valid_ranges(base_len: usize, patch: &[u8]) -> bool {
    visit_ranges(base_len, patch, |_, _| {}).is_some()
}

pub(super) fn apply(base: &[u8], patch: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(base.len().checked_add(patch.len())?);
    visit_ranges(base.len(), patch, |range, insert| {
        out.extend_from_slice(&base[range]);
        out.extend_from_slice(insert);
    })?;
    Some(out)
}

import { DEFAULT_DEVICE_NAME } from "./sync_policy.js";

/**
 * Browser-side merge kernel for pass.sync.bundle.v2.
 *
 * Authority: `pass_merge::v2` in core/pass_core/crates/merge (Rust).
 * Keep this file semantically aligned; prefer calling the Rust engine via
 * FFI/WASM when host embedding is available. Parity harness:
 * `js/check_merge_parity.mjs`.
 */

function asNumber(value) {
  const parsed = Number(value || 0);
  return Number.isFinite(parsed) ? parsed : 0;
}

function fallbackDeviceName(...candidates) {
  for (const value of candidates) {
    const trimmed = asString(value).trim();
    if (trimmed) return trimmed;
  }
  return DEFAULT_DEVICE_NAME;
}

function asString(value) {
  return String(value || "");
}

function stableTieValue(value) {
  // Locale-independent to match Swift String.lowercased() + lexicographic compare.
  return asString(value).trim().toLowerCase();
}

function accountSourceTieKey(account) {
  return [
    stableTieValue(account?.createdDeviceName),
    stableTieValue(account?.lastOperatedDeviceName),
    stableTieValue(account?.accountId),
    stableTieValue(account?.canonicalSite),
    stableTieValue(account?.usernameAtCreate),
    stableTieValue(account?.recordId || account?.id),
  ].join("\u0000");
}

function preferAccountSource(left, right) {
  return accountSourceTieKey(left) >= accountSourceTieKey(right) ? left : right;
}

function requireFunction(helpers, name) {
  const candidate = helpers?.[name];
  if (typeof candidate !== "function") {
    throw new Error(`sync_merge_core missing helper: ${name}`);
  }
  return candidate;
}

function resolveHelpers(helpers) {
  return {
    normalizeAccountShape: requireFunction(helpers, "normalizeAccountShape"),
    normalizeFolderIdList: requireFunction(helpers, "normalizeFolderIdList"),
    normalizeFolderId: requireFunction(helpers, "normalizeFolderId"),
    extractAccountFolderIds: requireFunction(helpers, "extractAccountFolderIds"),
    normalizeSites: requireFunction(helpers, "normalizeSites"),
    etldPlusOne: requireFunction(helpers, "etldPlusOne"),
    normalizePasskeyCredentialIds: requireFunction(helpers, "normalizePasskeyCredentialIds"),
    stableUuidFromText: requireFunction(helpers, "stableUuidFromText"),
    normalizePasskeyShape: requireFunction(helpers, "normalizePasskeyShape"),
    normalizePasskeyCreateCompatMethod: requireFunction(helpers, "normalizePasskeyCreateCompatMethod"),
    normalizeFolderShape: requireFunction(helpers, "normalizeFolderShape"),
    sortFoldersForDisplay: requireFunction(helpers, "sortFoldersForDisplay"),
    fixedNewAccountFolderId: asString(helpers?.fixedNewAccountFolderId).trim().toLowerCase(),
    fixedNewAccountFolderName: asString(helpers?.fixedNewAccountFolderName).trim() || "新账号",
  };
}

function newerField(
  lhsValue,
  lhsUpdatedAt,
  lhsDeviceName,
  lhsAccountUpdatedAt,
  rhsValue,
  rhsUpdatedAt,
  rhsDeviceName,
  rhsAccountUpdatedAt
) {
  const leftUpdated = asNumber(lhsUpdatedAt);
  const rightUpdated = asNumber(rhsUpdatedAt);
  if (leftUpdated > rightUpdated) return { value: asString(lhsValue), updatedAtMs: leftUpdated, deviceName: asString(lhsDeviceName) };
  if (rightUpdated > leftUpdated) return { value: asString(rhsValue), updatedAtMs: rightUpdated, deviceName: asString(rhsDeviceName) };

  const leftValue = asString(lhsValue);
  const rightValue = asString(rhsValue);
  if (leftValue === rightValue) {
    const leftDevice = stableTieValue(lhsDeviceName);
    const rightDevice = stableTieValue(rhsDeviceName);
    const deviceName = leftDevice >= rightDevice
      ? asString(lhsDeviceName).trim()
      : asString(rhsDeviceName).trim();
    return {
      value: leftValue,
      updatedAtMs: leftUpdated,
      deviceName: deviceName || DEFAULT_DEVICE_NAME,
    };
  }

  // Account-level updates can describe unrelated edits (for example a note
  // change). They must not make an older empty field erase a credential when
  // the field clocks are tied.
  if (!leftValue && rightValue) {
    return { value: rightValue, updatedAtMs: rightUpdated, deviceName: asString(rhsDeviceName) };
  }
  if (leftValue && !rightValue) {
    return { value: leftValue, updatedAtMs: leftUpdated, deviceName: asString(lhsDeviceName) };
  }

  const leftAccountUpdated = asNumber(lhsAccountUpdatedAt);
  const rightAccountUpdated = asNumber(rhsAccountUpdatedAt);
  if (leftAccountUpdated > rightAccountUpdated) {
    return { value: leftValue, updatedAtMs: leftUpdated, deviceName: asString(lhsDeviceName) };
  }
  if (rightAccountUpdated > leftAccountUpdated) {
    return { value: rightValue, updatedAtMs: rightUpdated, deviceName: asString(rhsDeviceName) };
  }

  const leftDevice = stableTieValue(lhsDeviceName);
  const rightDevice = stableTieValue(rhsDeviceName);
  if (leftDevice !== rightDevice) {
    return leftDevice > rightDevice
      ? { value: leftValue, updatedAtMs: leftUpdated, deviceName: asString(lhsDeviceName) }
      : { value: rightValue, updatedAtMs: rightUpdated, deviceName: asString(rhsDeviceName) };
  }
  // Raw lexicographic order matches Swift `lhsValue >= rhsValue`.
  return leftValue >= rightValue
    ? { value: leftValue, updatedAtMs: leftUpdated, deviceName: asString(lhsDeviceName) }
    : { value: rightValue, updatedAtMs: rightUpdated, deviceName: asString(rhsDeviceName) };
}

// 合并通用字段时钟。字段时钟存放在实体的 fieldClocks 映射中，
// 旧数据没有该映射时回退到实体级更新时间，保证历史数据仍可合并。
function fieldClock(entity, fieldName) {
  const snakeName = fieldName.replace(/[A-Z]/g, (letter) => "_" + letter.toLowerCase());
  const raw = entity?.fieldClocks?.[fieldName]
    || entity?.fieldClocks?.[snakeName]
    || entity?.field_clocks?.[fieldName]
    || entity?.field_clocks?.[snakeName]
    || {};
  return {
    updatedAtMs: asNumber(raw.updatedAtMs ?? raw.updated_at_ms ?? entity?.updatedAtMs ?? entity?.createdAtMs),
    deviceName: asString(raw.deviceName ?? raw.device_name ?? entity?.lastOperatedDeviceName).trim() || DEFAULT_DEVICE_NAME,
  };
}

function cloneFieldValue(value) {
  if (value == null || typeof value !== "object") return value;
  return JSON.parse(JSON.stringify(value));
}

function stableFieldValue(value) {
  if (value === undefined) return "__undefined__";
  const canonical = (item) => {
    if (Array.isArray(item)) return item.map(canonical);
    if (item && typeof item === "object") {
      return Object.fromEntries(Object.keys(item).sort().map((key) => [key, canonical(item[key])]));
    }
    return item;
  };
  try {
    return JSON.stringify(canonical(value));
  } catch {
    return String(value);
  }
}

// 与 Rust 合并核心保持一致：并发时间相同时，空值不会擦除已有值。
function emptyFieldValue(value) {
  return value == null
    || value === ""
    || (Array.isArray(value) && value.length === 0)
    || (value && typeof value === "object" && !Array.isArray(value) && Object.keys(value).length === 0);
}

function newerClockedField(left, right, fieldName) {
  return chooseClockedValues(
    left?.[fieldName],
    fieldClock(left, fieldName),
    asNumber(left?.updatedAtMs || left?.createdAtMs),
    right?.[fieldName],
    fieldClock(right, fieldName),
    asNumber(right?.updatedAtMs || right?.createdAtMs),
  );
}

function chooseClockedValues(leftValue, leftClock, leftParentAt, rightValue, rightClock, rightParentAt) {
  if (leftClock.updatedAtMs > rightClock.updatedAtMs) {
    return { value: cloneFieldValue(leftValue), clock: leftClock };
  }
  if (rightClock.updatedAtMs > leftClock.updatedAtMs) {
    return { value: cloneFieldValue(rightValue), clock: rightClock };
  }
  if (stableFieldValue(leftValue) === stableFieldValue(rightValue)) {
    return stableTieValue(leftClock.deviceName) >= stableTieValue(rightClock.deviceName)
      ? { value: cloneFieldValue(leftValue), clock: leftClock }
      : { value: cloneFieldValue(rightValue), clock: rightClock };
  }
  if (emptyFieldValue(leftValue) && !emptyFieldValue(rightValue)) {
    return { value: cloneFieldValue(rightValue), clock: rightClock };
  }
  if (emptyFieldValue(rightValue) && !emptyFieldValue(leftValue)) {
    return { value: cloneFieldValue(leftValue), clock: leftClock };
  }
  if (leftParentAt > rightParentAt) {
    return { value: cloneFieldValue(leftValue), clock: leftClock };
  }
  if (rightParentAt > leftParentAt) {
    return { value: cloneFieldValue(rightValue), clock: rightClock };
  }
  const leftDevice = stableTieValue(leftClock.deviceName);
  const rightDevice = stableTieValue(rightClock.deviceName);
  if (leftDevice !== rightDevice) {
    return leftDevice > rightDevice
      ? { value: cloneFieldValue(leftValue), clock: leftClock }
      : { value: cloneFieldValue(rightValue), clock: rightClock };
  }
  const leftStable = stableFieldValue(leftValue);
  const rightStable = stableFieldValue(rightValue);
  return leftStable >= rightStable
    ? { value: cloneFieldValue(leftValue), clock: leftClock }
    : { value: cloneFieldValue(rightValue), clock: rightClock };
}

function mergePinnedViewsField(left, right) {
  const leftViews = left?.pinnedViews && typeof left.pinnedViews === "object" && !Array.isArray(left.pinnedViews) ? left.pinnedViews : {};
  const rightViews = right?.pinnedViews && typeof right.pinnedViews === "object" && !Array.isArray(right.pinnedViews) ? right.pinnedViews : {};
  const scopes = [...new Set([...Object.keys(leftViews), ...Object.keys(rightViews)])].sort();
  const value = {};
  const clocks = {};
  for (const scope of scopes) {
    const leftPresent = Object.prototype.hasOwnProperty.call(leftViews, scope);
    const rightPresent = Object.prototype.hasOwnProperty.call(rightViews, scope);
    const clockName = `pinnedViews.${scope}`;
    const leftClock = left?.fieldClocks?.[clockName] || left?.field_clocks?.[clockName]
      ? fieldClock(left, clockName)
      : fieldClock(left, "pinnedViews");
    const rightClock = right?.fieldClocks?.[clockName] || right?.field_clocks?.[clockName]
      ? fieldClock(right, clockName)
      : fieldClock(right, "pinnedViews");
    const winner = leftPresent && !rightPresent
      ? { value: cloneFieldValue(leftViews[scope]), clock: leftClock }
      : !leftPresent && rightPresent
        ? { value: cloneFieldValue(rightViews[scope]), clock: rightClock }
        : chooseClockedValues(
          leftViews[scope], leftClock, asNumber(left?.updatedAtMs || left?.createdAtMs),
          rightViews[scope], rightClock, asNumber(right?.updatedAtMs || right?.createdAtMs),
        );
    if (winner.value !== undefined && winner.value !== null) value[scope] = winner.value;
    clocks[clockName] = winner.clock;
  }
  clocks.pinnedViews = chooseClockedValues(
    left?.pinnedViews, fieldClock(left, "pinnedViews"), asNumber(left?.updatedAtMs || left?.createdAtMs),
    right?.pinnedViews, fieldClock(right, "pinnedViews"), asNumber(right?.updatedAtMs || right?.createdAtMs),
  ).clock;
  return { value: scopes.length ? value : null, clocks };
}

function mergeFieldClocks(left, right, fields = []) {
  const merged = {};
  const names = new Set([
    ...Object.keys(left?.fieldClocks || left?.field_clocks || {}),
    ...Object.keys(right?.fieldClocks || right?.field_clocks || {}),
    ...fields,
  ]);
  for (const fieldName of [...names].sort()) {
    const leftExplicit = left?.fieldClocks?.[fieldName] || left?.field_clocks?.[fieldName];
    const rightExplicit = right?.fieldClocks?.[fieldName] || right?.field_clocks?.[fieldName];
    if (leftExplicit && !rightExplicit) {
      merged[fieldName] = fieldClock(left, fieldName);
      continue;
    }
    if (rightExplicit && !leftExplicit) {
      merged[fieldName] = fieldClock(right, fieldName);
      continue;
    }
    const leftClock = fieldClock(left, fieldName);
    const rightClock = fieldClock(right, fieldName);
    const winner = leftClock.updatedAtMs > rightClock.updatedAtMs
      || (leftClock.updatedAtMs === rightClock.updatedAtMs
        && stableTieValue(leftClock.deviceName) >= stableTieValue(rightClock.deviceName))
      ? leftClock
      : rightClock;
    if (winner.updatedAtMs || winner.deviceName) merged[fieldName] = winner;
  }
  return merged;
}

function mergeFolderMembershipStates(left, right) {
  const collect = (account) => {
    const states = account?.folderMembershipStates && typeof account.folderMembershipStates === "object"
      ? account.folderMembershipStates
      : {};
    const result = new Map();
    for (const [rawId, rawState] of Object.entries(states)) {
      const id = asString(rawId).trim().toLowerCase();
      if (!id) continue;
      result.set(id, {
        isDeleted: Boolean(rawState?.isDeleted),
        updatedAtMs: asNumber(rawState?.updatedAtMs || account?.updatedAtMs || account?.createdAtMs),
        deviceName: asString(rawState?.deviceName || account?.lastOperatedDeviceName).trim(),
      });
    }
    for (const rawId of account?.folderIds || []) {
      const id = asString(rawId).trim().toLowerCase();
      if (id && !result.has(id)) result.set(id, { isDeleted: false, updatedAtMs: asNumber(account?.updatedAtMs || account?.createdAtMs), deviceName: asString(account?.lastOperatedDeviceName).trim() });
    }
    return result;
  };
  const merged = collect(left);
  for (const [id, incoming] of collect(right)) {
    const current = merged.get(id);
    if (!current || shouldPreferRelationState(incoming, current)) {
      merged.set(id, incoming);
    }
  }
  return Object.fromEntries([...merged.entries()].sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0));
}

function shouldPreferRelationState(incoming, current) {
  if (incoming.updatedAtMs > current.updatedAtMs) return true;
  if (incoming.updatedAtMs < current.updatedAtMs) return false;
  if (incoming.isDeleted && !current.isDeleted) return true;
  if (incoming.isDeleted === current.isDeleted) {
    // Match newerField / macOS: case-insensitive device name tie-break.
    return stableTieValue(incoming.deviceName) > stableTieValue(current.deviceName);
  }
  return false;
}

function mergeRelationStates(left, right, stateKey, leftValues, rightValues, normalizeId) {
  const collect = (account, values) => {
    const states = account?.[stateKey] && typeof account[stateKey] === "object" ? account[stateKey] : {};
    const result = new Map();
    for (const [rawId, rawState] of Object.entries(states)) {
      const id = normalizeId(rawId);
      if (!id) continue;
      result.set(id, {
        isDeleted: Boolean(rawState?.isDeleted),
        updatedAtMs: asNumber(rawState?.updatedAtMs || account?.updatedAtMs || account?.createdAtMs),
        deviceName: asString(rawState?.deviceName || account?.lastOperatedDeviceName).trim(),
      });
    }
    for (const rawId of values || []) {
      const id = normalizeId(rawId);
      if (id && !result.has(id)) result.set(id, { isDeleted: false, updatedAtMs: asNumber(account?.updatedAtMs || account?.createdAtMs), deviceName: asString(account?.lastOperatedDeviceName).trim() });
    }
    return result;
  };
  const merged = collect(left, leftValues);
  for (const [id, incoming] of collect(right, rightValues)) {
    const current = merged.get(id);
    if (!current || shouldPreferRelationState(incoming, current)) merged.set(id, incoming);
  }
  return Object.fromEntries([...merged.entries()].sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0));
}

function mergeSameAccount(lhs, rhs, h) {
  const left = h.normalizeAccountShape(lhs);
  const right = h.normalizeAccountShape(rhs);
  const primary = asNumber(left.createdAtMs) < asNumber(right.createdAtMs)
    ? left
    : asNumber(right.createdAtMs) < asNumber(left.createdAtMs)
      ? right
      : preferAccountSource(left, right);
  const secondary = primary === left ? right : left;

  const siteAliasStates = mergeRelationStates(left, right, "siteAliasStates", left.sites, right.sites, (id) => asString(id).trim().toLowerCase());
  const mergedSites = h.normalizeSites(Object.entries(siteAliasStates).filter(([, state]) => !state.isDeleted).map(([id]) => id));
  const canonicalBySites = h.etldPlusOne(mergedSites[0] || "");
  const canonicalSite = canonicalBySites || primary.canonicalSite || secondary.canonicalSite || "";
  const folderMembershipStates = mergeFolderMembershipStates(left, right);
  const mergedFolderIds = h.normalizeFolderIdList(Object.entries(folderMembershipStates)
    .filter(([, state]) => !state.isDeleted)
    .map(([id]) => id));

  const usernameField = newerField(
    left.username,
    left.usernameUpdatedAtMs,
    left.usernameUpdatedDeviceName,
    left.updatedAtMs,
    right.username,
    right.usernameUpdatedAtMs,
    right.usernameUpdatedDeviceName,
    right.updatedAtMs
  );
  const passwordField = newerField(
    left.password,
    left.passwordUpdatedAtMs,
    left.passwordUpdatedDeviceName,
    left.updatedAtMs,
    right.password,
    right.passwordUpdatedAtMs,
    right.passwordUpdatedDeviceName,
    right.updatedAtMs
  );
  const totpField = newerField(
    left.totpSecret,
    left.totpUpdatedAtMs,
    left.totpUpdatedDeviceName,
    left.updatedAtMs,
    right.totpSecret,
    right.totpUpdatedAtMs,
    right.totpUpdatedDeviceName,
    right.updatedAtMs
  );
  const recoveryField = newerField(
    left.recoveryCodes,
    left.recoveryCodesUpdatedAtMs,
    left.recoveryCodesUpdatedDeviceName,
    left.updatedAtMs,
    right.recoveryCodes,
    right.recoveryCodesUpdatedAtMs,
    right.recoveryCodesUpdatedDeviceName,
    right.updatedAtMs
  );
  const noteField = newerField(
    left.note,
    left.noteUpdatedAtMs,
    left.noteUpdatedDeviceName,
    left.updatedAtMs,
    right.note,
    right.noteUpdatedAtMs,
    right.noteUpdatedDeviceName,
    right.updatedAtMs
  );
  const accountClockedNames = [
    "canonicalSite", "usernameAtCreate", "isPinned", "pinnedSortOrder",
    "regularSortOrder", "pinnedViews",
  ];
  const accountClockedFields = Object.fromEntries(accountClockedNames.map((fieldName) => [
    fieldName,
    newerClockedField(left, right, fieldName),
  ]));
  const pinnedViewsField = mergePinnedViewsField(left, right);
  accountClockedFields.pinnedViews = { value: pinnedViewsField.value, clock: pinnedViewsField.clocks.pinnedViews };
  const accountFieldClocks = mergeFieldClocks(left, right, accountClockedNames);
  for (const fieldName of accountClockedNames) {
    accountFieldClocks[fieldName] = accountClockedFields[fieldName].clock;
  }
  Object.assign(accountFieldClocks, pinnedViewsField.clocks);

  const passkeyLinkStates = mergeRelationStates(left, right, "passkeyLinkStates", left.passkeyCredentialIds, right.passkeyCredentialIds, (id) => asString(id).trim());
  const mergedPasskeyIds = h.normalizePasskeyCredentialIds(Object.entries(passkeyLinkStates).filter(([, state]) => !state.isDeleted).map(([id]) => id));
  const passkeyUpdatedAtMs = Math.max(
    asNumber(left.passkeyUpdatedAtMs || left.updatedAtMs || left.createdAtMs),
    asNumber(right.passkeyUpdatedAtMs || right.updatedAtMs || right.createdAtMs)
  );
  const leftPasskeyActivity = asNumber(left.passkeyUpdatedAtMs || left.updatedAtMs || left.createdAtMs);
  const rightPasskeyActivity = asNumber(right.passkeyUpdatedAtMs || right.updatedAtMs || right.createdAtMs);
  const passkeySource = leftPasskeyActivity > rightPasskeyActivity
    ? left
    : rightPasskeyActivity > leftPasskeyActivity
      ? right
      : preferAccountSource(left, right);
  const passkeyUpdatedDeviceName = asString(passkeySource.passkeyUpdatedDeviceName).trim()
    || asString(passkeySource.lastOperatedDeviceName).trim()
    || DEFAULT_DEVICE_NAME;

  const latestContentUpdatedAt = Math.max(
    usernameField.updatedAtMs,
    passwordField.updatedAtMs,
    totpField.updatedAtMs,
    recoveryField.updatedAtMs,
    noteField.updatedAtMs,
    passkeyUpdatedAtMs
  );

  const leftDeletedAt = left.isDeleted ? asNumber(left.deletedAtMs) : 0;
  const rightDeletedAt = right.isDeleted ? asNumber(right.deletedAtMs) : 0;
  const latestDeletedAt = Math.max(leftDeletedAt, rightDeletedAt);
  // A restore updates the record's account timestamp but clears deletedAtMs.
  // Include that timestamp so a later restore can deterministically beat an
  // older deletion tombstone.
  const latestActivityAt = Math.max(latestContentUpdatedAt, left.updatedAtMs, right.updatedAtMs);
  const keepDeleted = latestDeletedAt > 0 && latestDeletedAt >= latestActivityAt;
  const keepPermanentlyDeleted = Boolean(left.isPermanentlyDeleted || right.isPermanentlyDeleted);
  const deletedDeviceName = leftDeletedAt > rightDeletedAt
    ? asString(left.deletedDeviceName).trim()
    : rightDeletedAt > leftDeletedAt
      ? asString(right.deletedDeviceName).trim()
      : (stableTieValue(left.deletedDeviceName) >= stableTieValue(right.deletedDeviceName)
        ? asString(left.deletedDeviceName).trim()
        : asString(right.deletedDeviceName).trim());

  const leftUpdatedAt = asNumber(left.updatedAtMs);
  const rightUpdatedAt = asNumber(right.updatedAtMs);
  const newerAccount = leftUpdatedAt > rightUpdatedAt
    ? left
    : rightUpdatedAt > leftUpdatedAt
      ? right
      : preferAccountSource(left, right);
  const olderAccount = newerAccount === left ? right : left;

  const createdAtMs = Math.min(asNumber(left.createdAtMs), asNumber(right.createdAtMs));
  const updatedAtMs = Math.max(
    leftUpdatedAt,
    rightUpdatedAt,
    latestContentUpdatedAt,
    latestDeletedAt,
    createdAtMs
  );

  const usernameAtCreate = asString(primary.usernameAtCreate).trim()
    || asString(secondary.usernameAtCreate).trim()
    || asString(primary.username).trim()
    || asString(secondary.username).trim();
  const createdDeviceName = asString(primary.createdDeviceName).trim()
    || asString(secondary.createdDeviceName).trim()
    || asString(primary.lastOperatedDeviceName).trim()
    || asString(secondary.lastOperatedDeviceName).trim()
    || DEFAULT_DEVICE_NAME;
  const lastOperatedDeviceName = asString(newerAccount.lastOperatedDeviceName).trim()
    || asString(olderAccount.lastOperatedDeviceName).trim()
    || DEFAULT_DEVICE_NAME;

  return {
    recordId:
      primary.recordId
      || left.recordId
      || right.recordId
      || h.stableUuidFromText(`${primary.accountId}|${createdAtMs}`),
    accountId: primary.accountId,
    canonicalSite: asString(accountClockedFields.canonicalSite.value).trim() || canonicalSite,
    usernameAtCreate: asString(accountClockedFields.usernameAtCreate.value).trim() || usernameAtCreate,
    isPinned: Boolean(accountClockedFields.isPinned.value),
    pinnedSortOrder: accountClockedFields.pinnedSortOrder.value == null ? null : asNumber(accountClockedFields.pinnedSortOrder.value),
    regularSortOrder: accountClockedFields.regularSortOrder.value == null ? null : asNumber(accountClockedFields.regularSortOrder.value),
    pinnedViews: accountClockedFields.pinnedViews.value == null
      ? null
      : cloneFieldValue(accountClockedFields.pinnedViews.value),
    fieldClocks: accountFieldClocks,
    folderId: mergedFolderIds[0] || (newerAccount.folderId == null ? null : h.normalizeFolderId(newerAccount.folderId)),
    folderIds: mergedFolderIds,
    folderMembershipStates,
    // Empty is intentional: every site may be tombstoned. Never revive primary.sites.
    sites: mergedSites,
    siteAliasStates,
    username: usernameField.value,
    password: passwordField.value,
    totpSecret: totpField.value,
    recoveryCodes: recoveryField.value,
    note: noteField.value,
    passkeyCredentialIds: mergedPasskeyIds,
    passkeyLinkStates,
    usernameUpdatedAtMs: usernameField.updatedAtMs,
    usernameUpdatedDeviceName: usernameField.deviceName,
    passwordUpdatedAtMs: passwordField.updatedAtMs,
    passwordUpdatedDeviceName: passwordField.deviceName,
    totpUpdatedAtMs: totpField.updatedAtMs,
    totpUpdatedDeviceName: totpField.deviceName,
    recoveryCodesUpdatedAtMs: recoveryField.updatedAtMs,
    recoveryCodesUpdatedDeviceName: recoveryField.deviceName,
    noteUpdatedAtMs: noteField.updatedAtMs,
    noteUpdatedDeviceName: noteField.deviceName,
    passkeyUpdatedAtMs,
    passkeyUpdatedDeviceName,
    isDeleted: keepPermanentlyDeleted || keepDeleted,
    isPermanentlyDeleted: keepPermanentlyDeleted,
    deletedAtMs: keepPermanentlyDeleted || keepDeleted ? latestDeletedAt || updatedAtMs : null,
    deletedDeviceName: keepPermanentlyDeleted || keepDeleted ? (deletedDeviceName || lastOperatedDeviceName) : "",
    createdAtMs,
    updatedAtMs,
    lastOperatedDeviceName,
    createdDeviceName,
  };
}

function mergeSamePasskey(lhs, rhs, h) {
  const left = h.normalizePasskeyShape(lhs);
  const right = h.normalizePasskeyShape(rhs);
  const leftUpdated = asNumber(left.updatedAtMs || left.createdAtMs);
  const rightUpdated = asNumber(right.updatedAtMs || right.createdAtMs);
  const leftDeletedAt = left.isDeleted ? asNumber(left.deletedAtMs) : 0;
  const rightDeletedAt = right.isDeleted ? asNumber(right.deletedAtMs) : 0;
  const latestDeletedAt = Math.max(leftDeletedAt, rightDeletedAt);
  const keepPermanentlyDeleted = Boolean(left.isPermanentlyDeleted || right.isPermanentlyDeleted);
  const keepDeleted = keepPermanentlyDeleted || (latestDeletedAt > 0 && latestDeletedAt >= Math.max(leftUpdated, rightUpdated));
  const deletedDeviceName = leftDeletedAt >= rightDeletedAt
    ? asString(left.deletedDeviceName).trim()
    : asString(right.deletedDeviceName).trim();
  const newer = leftUpdated >= rightUpdated ? left : right;
  const older = newer === left ? right : left;
  const passkeyClockedNames = [
    "rpId", "userName", "displayName", "userHandleB64u", "alg", "privateJwk",
    "publicJwk", "hmacSecretB64u", "mode", "createCompatMethod",
  ];
  const passkeyClockedFields = Object.fromEntries(passkeyClockedNames.map((fieldName) => [
    fieldName,
    newerClockedField(left, right, fieldName),
  ]));
  const passkeyFieldClocks = mergeFieldClocks(left, right, passkeyClockedNames);
  for (const fieldName of passkeyClockedNames) {
    passkeyFieldClocks[fieldName] = passkeyClockedFields[fieldName].clock;
  }
  const resolvedAlg = asNumber(newer.alg || older.alg || -7);

  return {
    credentialIdB64u: newer.credentialIdB64u || older.credentialIdB64u,
    rpId: asString(passkeyClockedFields.rpId.value),
    userName: asString(passkeyClockedFields.userName.value),
    displayName: asString(passkeyClockedFields.displayName.value),
    userHandleB64u: asString(passkeyClockedFields.userHandleB64u.value),
    alg: asNumber(passkeyClockedFields.alg.value ?? -7),
    signCount: Math.max(asNumber(left.signCount), asNumber(right.signCount)),
    backupEligible: Boolean(left.backupEligible || right.backupEligible),
    backupState: Boolean(left.backupEligible || right.backupEligible)
      && Boolean(left.backupState || right.backupState),
    privateJwk: passkeyClockedFields.privateJwk.value ?? null,
    publicJwk: passkeyClockedFields.publicJwk.value ?? null,
    hmacSecretB64u: passkeyClockedFields.hmacSecretB64u.value ?? null,
    createdAtMs: Math.min(asNumber(left.createdAtMs), asNumber(right.createdAtMs)),
    updatedAtMs: Math.max(leftUpdated, rightUpdated),
    lastUsedAtMs: Math.max(asNumber(left.lastUsedAtMs), asNumber(right.lastUsedAtMs)) || null,
    mode: asString(passkeyClockedFields.mode.value || "managed"),
    createCompatMethod: h.normalizePasskeyCreateCompatMethod(asString(passkeyClockedFields.createCompatMethod.value), asNumber(passkeyClockedFields.alg.value ?? resolvedAlg)),
    fieldClocks: passkeyFieldClocks,
    isDeleted: keepDeleted,
    isPermanentlyDeleted: keepPermanentlyDeleted,
    deletedAtMs: keepDeleted ? (latestDeletedAt || Math.max(leftUpdated, rightUpdated)) : null,
    deletedDeviceName: keepDeleted ? (deletedDeviceName || DEFAULT_DEVICE_NAME) : "",
  };
}

function mergeSameFolder(lhs, rhs, h) {
  const left = h.normalizeFolderShape(lhs);
  const right = h.normalizeFolderShape(rhs);
  const id = h.normalizeFolderId(left.id || right.id);
  const leftUpdatedAt = asNumber(left.updatedAtMs || left.createdAtMs);
  const rightUpdatedAt = asNumber(right.updatedAtMs || right.createdAtMs);
  const leftDeletedAt = left.isDeleted ? asNumber(left.deletedAtMs) : 0;
  const rightDeletedAt = right.isDeleted ? asNumber(right.deletedAtMs) : 0;
  const latestDeletedAt = Math.max(leftDeletedAt, rightDeletedAt);
  const keepPermanentlyDeleted = Boolean(left.isPermanentlyDeleted || right.isPermanentlyDeleted);
  const keepDeleted = keepPermanentlyDeleted || (latestDeletedAt > 0 && latestDeletedAt >= Math.max(leftUpdatedAt, rightUpdatedAt));
  const deletedDeviceName = leftDeletedAt >= rightDeletedAt
    ? asString(left.deletedDeviceName).trim()
    : asString(right.deletedDeviceName).trim();
  const orderFromRight = preferRemoteOrder(
    left.regularOrderUpdatedAtMs,
    left.regularOrderUpdatedDeviceName,
    right.regularOrderUpdatedAtMs,
    right.regularOrderUpdatedDeviceName,
  );
  const orderSource = orderFromRight ? right : left;
  const regularOrderFields = {
    regularAccountIds: Array.isArray(orderSource.regularAccountIds)
      ? [...orderSource.regularAccountIds]
      : [],
    regularOrderUpdatedAtMs: asNumber(orderSource.regularOrderUpdatedAtMs),
    regularOrderUpdatedDeviceName: asString(orderSource.regularOrderUpdatedDeviceName).trim(),
  };
  const folderClockedNames = ["name", "matchedSites", "autoAddMatchingSites"];
  const folderClockedFields = Object.fromEntries(folderClockedNames.map((fieldName) => [
    fieldName,
    newerClockedField(left, right, fieldName),
  ]));
  const folderFieldClocks = mergeFieldClocks(left, right, folderClockedNames);
  for (const fieldName of folderClockedNames) {
    folderFieldClocks[fieldName] = folderClockedFields[fieldName].clock;
  }
  if (id === h.fixedNewAccountFolderId) {
    return {
      id,
      name: h.fixedNewAccountFolderName,
      ...regularOrderFields,
      matchedSites: Array.isArray(folderClockedFields.matchedSites.value) ? cloneFieldValue(folderClockedFields.matchedSites.value) : [],
      autoAddMatchingSites: Boolean(folderClockedFields.autoAddMatchingSites.value),
      fieldClocks: folderFieldClocks,
      isDeleted: keepDeleted,
      isPermanentlyDeleted: keepPermanentlyDeleted,
      deletedAtMs: keepDeleted ? (latestDeletedAt || Math.max(leftUpdatedAt, rightUpdatedAt)) : null,
      deletedDeviceName: keepDeleted ? (deletedDeviceName || DEFAULT_DEVICE_NAME) : "",
      createdAtMs: Math.min(asNumber(left.createdAtMs), asNumber(right.createdAtMs)),
      updatedAtMs: Math.max(leftUpdatedAt, rightUpdatedAt),
    };
  }

  const leftName = asString(left.name).trim();
  const rightName = asString(right.name).trim();
  let name = leftName || rightName || `未命名文件夹 ${id.slice(0, 8)}`;
  if (rightUpdatedAt > leftUpdatedAt && rightName) {
    name = rightName;
  } else if (leftUpdatedAt > rightUpdatedAt && leftName) {
    name = leftName;
  }

  return {
    id,
    name: asString(folderClockedFields.name.value).trim() || name,
    ...regularOrderFields,
    matchedSites: Array.isArray(folderClockedFields.matchedSites.value) ? cloneFieldValue(folderClockedFields.matchedSites.value) : [],
    autoAddMatchingSites: Boolean(folderClockedFields.autoAddMatchingSites.value),
    fieldClocks: folderFieldClocks,
    isDeleted: keepDeleted,
    isPermanentlyDeleted: keepPermanentlyDeleted,
    deletedAtMs: keepDeleted ? (latestDeletedAt || Math.max(leftUpdatedAt, rightUpdatedAt)) : null,
    deletedDeviceName: keepDeleted ? (deletedDeviceName || DEFAULT_DEVICE_NAME) : "",
    createdAtMs: Math.min(asNumber(left.createdAtMs), asNumber(right.createdAtMs)),
    updatedAtMs: Math.max(leftUpdatedAt, rightUpdatedAt),
  };
}

export function mergeAccountCollections(local, remote, helpers) {
  const h = resolveHelpers(helpers);
  const merged = [];

  for (const account of [...(Array.isArray(local) ? local : []), ...(Array.isArray(remote) ? remote : [])]) {
    const normalized = h.normalizeAccountShape(account);
    const accountId = asString(normalized.accountId).trim();
    const recordId = asString(normalized.recordId || normalized.id).trim().toLowerCase();
    if (!accountId && !recordId) continue;
    const existingIndex = merged.findIndex((candidate) => {
      const candidateAccountId = asString(candidate.accountId).trim();
      const candidateRecordId = asString(candidate.recordId || candidate.id).trim().toLowerCase();
      // A stable recordId is authoritative. Only records that genuinely lack
      // both stable ids may use the historical accountId fallback; otherwise
      // two re-created records with the same accountId would be fused.
      if (recordId) return candidateRecordId === recordId;
      return !candidateRecordId && accountId && candidateAccountId === accountId;
    });
    if (existingIndex >= 0) {
      merged[existingIndex] = mergeSameAccount(merged[existingIndex], normalized, h);
    } else {
      merged.push(normalized);
    }
  }

  // Entity array order is transport canonicalization, not display order. The
  // display order lives in allRegularAccountIds / regularAccountIds; sorting
  // here keeps a logically identical merge byte-stable across A→B and B→A.
  return merged.filter(Boolean).sort((left, right) => {
    const leftRecordId = asString(left?.recordId || left?.id).trim().toLowerCase();
    const rightRecordId = asString(right?.recordId || right?.id).trim().toLowerCase();
    if (leftRecordId < rightRecordId) return -1;
    if (leftRecordId > rightRecordId) return 1;
    const leftAccountId = asString(left?.accountId).trim().toLowerCase();
    const rightAccountId = asString(right?.accountId).trim().toLowerCase();
    if (leftAccountId < rightAccountId) return -1;
    if (leftAccountId > rightAccountId) return 1;
    return 0;
  });
}

export function mergePasskeyCollections(local, remote, helpers) {
  const h = resolveHelpers(helpers);
  const mergedById = new Map();
  const source = [...(Array.isArray(local) ? local : []), ...(Array.isArray(remote) ? remote : [])];

  for (const passkey of source) {
    const normalized = h.normalizePasskeyShape(passkey);
    const id = asString(normalized.credentialIdB64u).trim();
    if (!id) continue;
    if (mergedById.has(id)) {
      mergedById.set(id, mergeSamePasskey(mergedById.get(id), normalized, h));
    } else {
      mergedById.set(id, normalized);
    }
  }

  return Array.from(mergedById.values()).sort((a, b) => {
    const left = asNumber(a?.updatedAtMs || a?.createdAtMs);
    const right = asNumber(b?.updatedAtMs || b?.createdAtMs);
    if (left !== right) return right - left;
    const leftId = asString(a?.credentialIdB64u);
    const rightId = asString(b?.credentialIdB64u);
    if (leftId < rightId) return -1;
    if (leftId > rightId) return 1;
    return 0;
  });
}

export function mergeFolderCollections(local, remote, helpers) {
  const h = resolveHelpers(helpers);
  const merged = new Map();
  const source = [...(Array.isArray(local) ? local : []), ...(Array.isArray(remote) ? remote : [])];
  for (const folder of source) {
    const normalized = h.normalizeFolderShape(folder);
    const id = h.normalizeFolderId(normalized.id);
    if (!id) continue;
    if (merged.has(id)) {
      merged.set(id, mergeSameFolder(merged.get(id), normalized, h));
    } else {
      merged.set(id, normalized);
    }
  }

  const existingFixed = merged.get(h.fixedNewAccountFolderId);
  if (!existingFixed) {
    merged.set(
      h.fixedNewAccountFolderId,
      h.normalizeFolderShape({
        id: h.fixedNewAccountFolderId,
        name: h.fixedNewAccountFolderName,
        createdAtMs: 0,
      })
    );
  } else {
    merged.set(
      h.fixedNewAccountFolderId,
      {
        ...existingFixed,
        id: h.fixedNewAccountFolderId,
        name: h.fixedNewAccountFolderName,
      }
    );
  }

  return h.sortFoldersForDisplay(Array.from(merged.values()));
}

function preferRemoteOrder(localUpdatedAtMs, localDeviceName, remoteUpdatedAtMs, remoteDeviceName) {
  return asNumber(remoteUpdatedAtMs) > asNumber(localUpdatedAtMs)
    || (asNumber(remoteUpdatedAtMs) === asNumber(localUpdatedAtMs)
      && stableTieValue(remoteDeviceName) > stableTieValue(localDeviceName));
}

function mergeOrderIds(local, remote, localUpdatedAtMs, localDeviceName, remoteUpdatedAtMs, remoteDeviceName) {
  const remoteWins = preferRemoteOrder(
    localUpdatedAtMs,
    localDeviceName,
    remoteUpdatedAtMs,
    remoteDeviceName,
  );
  const winner = remoteWins ? remote : local;
  const loser = remoteWins ? local : remote;
  const seen = new Set();
  return [...(Array.isArray(winner) ? winner : []), ...(Array.isArray(loser) ? loser : [])]
    .map((id) => asString(id).trim().toLowerCase())
    .filter((id) => id && !seen.has(id) && seen.add(id));
}

function normalizeRegularOrder(savedIds, accounts, folderId, helpers) {
  const normalizedFolderId = folderId == null ? null : helpers.normalizeFolderId(folderId);
  const eligible = (account) => {
    if (account?.isDeleted || account?.isPermanentlyDeleted) return false;
    if (normalizedFolderId == null) return true;
    return helpers.extractAccountFolderIds(account)
      .some((id) => helpers.normalizeFolderId(id) === normalizedFolderId);
  };
  const valid = new Map();
  for (const account of accounts) {
    const id = asString(account?.recordId || account?.id).trim().toLowerCase();
    if (id && eligible(account)) valid.set(id, account);
  }
  const result = [];
  const seen = new Set();
  for (const rawId of Array.isArray(savedIds) ? savedIds : []) {
    const id = asString(rawId).trim().toLowerCase();
    if (id && valid.has(id) && !seen.has(id)) {
      seen.add(id);
      result.push(id);
    }
  }
  const missing = [...valid.entries()]
    .filter(([id]) => !seen.has(id))
    .sort(([, left], [, right]) => (
      asNumber(left?.regularSortOrder) - asNumber(right?.regularSortOrder)
      || asNumber(right?.updatedAtMs) - asNumber(left?.updatedAtMs)
      || asString(left?.recordId || left?.id).localeCompare(asString(right?.recordId || right?.id))
    ));
  result.push(...missing.map(([id]) => id));
  return result;
}

export function normalizeAllRegularOrder(savedIds, accounts, helpers) {
  const h = resolveHelpers(helpers);
  return normalizeRegularOrder(savedIds, accounts, null, h);
}

export function normalizeFolderRegularOrder(savedIds, folderId, accounts, helpers) {
  const h = resolveHelpers(helpers);
  return normalizeRegularOrder(savedIds, accounts, folderId, h);
}

export function normalizeFolderRegularOrders(folders, accounts, helpers) {
  const h = resolveHelpers(helpers);
  return (Array.isArray(folders) ? folders : []).map((folder) => {
    const next = { ...folder };
    next.regularAccountIds = next.isDeleted || next.isPermanentlyDeleted
      ? []
      : normalizeRegularOrder(next.regularAccountIds, accounts, next.id, h);
    return next;
  });
}

export function applyFolderOrder(folders, savedIds, helpers) {
  const h = resolveHelpers(helpers);
  const byId = new Map((Array.isArray(folders) ? folders : [])
    .map((folder) => [h.normalizeFolderId(folder?.id), folder])
    .filter(([id]) => id));
  const order = [];
  const seen = new Set();
  const fixedId = h.fixedNewAccountFolderId;
  if (byId.get(fixedId) && !byId.get(fixedId).isDeleted && !byId.get(fixedId).isPermanentlyDeleted) {
    order.push(fixedId);
    seen.add(fixedId);
  }
  for (const rawId of Array.isArray(savedIds) ? savedIds : []) {
    const id = h.normalizeFolderId(rawId);
    const folder = byId.get(id);
    if (folder && !folder.isDeleted && !folder.isPermanentlyDeleted && !seen.has(id)) {
      order.push(id);
      seen.add(id);
    }
  }
  for (const [id, folder] of byId) {
    if (!folder.isDeleted && !folder.isPermanentlyDeleted && !seen.has(id)) {
      order.push(id);
      seen.add(id);
    }
  }
  const ordered = [];
  for (const id of order) {
    if (byId.has(id)) ordered.push(byId.get(id));
  }
  for (const [id, folder] of byId) {
    if (!seen.has(id)) ordered.push(folder);
  }
  return { folders: ordered, folderOrderIds: order };
}

/** Merge a complete sync payload, including all independent order scopes. */
export function mergeSyncPayloads(localInput, remoteInput, helpers) {
  const h = resolveHelpers(helpers);
  const local = localInput && typeof localInput === "object" ? localInput : {};
  const remote = remoteInput && typeof remoteInput === "object" ? remoteInput : {};
  let accounts = mergeAccountCollections(local.accounts, remote.accounts, h);
  let folders = mergeFolderCollections(local.folders, remote.folders, h);
  const passkeys = mergePasskeyCollections(local.passkeys, remote.passkeys, h);
  accounts = reconcileAccountFolders(accounts, folders, h);
  const allOrderFromRemote = preferRemoteOrder(
    local.allRegularOrderUpdatedAtMs,
    local.allRegularOrderUpdatedDeviceName,
    remote.allRegularOrderUpdatedAtMs,
    remote.allRegularOrderUpdatedDeviceName,
  );
  const folderOrderFromRemote = preferRemoteOrder(
    local.folderOrderUpdatedAtMs,
    local.folderOrderUpdatedDeviceName,
    remote.folderOrderUpdatedAtMs,
    remote.folderOrderUpdatedDeviceName,
  );
  const allRegularAccountIds = normalizeRegularOrder(
    mergeOrderIds(
      local.allRegularAccountIds,
      remote.allRegularAccountIds,
      local.allRegularOrderUpdatedAtMs,
      local.allRegularOrderUpdatedDeviceName,
      remote.allRegularOrderUpdatedAtMs,
      remote.allRegularOrderUpdatedDeviceName,
    ),
    accounts,
    null,
    h,
  );
  folders = normalizeFolderRegularOrders(folders, accounts, h);
  const folderOrderIds = mergeOrderIds(
    local.folderOrderIds,
    remote.folderOrderIds,
    local.folderOrderUpdatedAtMs,
    local.folderOrderUpdatedDeviceName,
    remote.folderOrderUpdatedAtMs,
    remote.folderOrderUpdatedDeviceName,
  );
  const folderResult = applyFolderOrder(folders, folderOrderIds, h);
  return {
    accounts,
    folders: folderResult.folders,
    passkeys,
    allRegularAccountIds,
    allRegularOrderUpdatedAtMs: allOrderFromRemote
      ? asNumber(remote.allRegularOrderUpdatedAtMs)
      : asNumber(local.allRegularOrderUpdatedAtMs),
    allRegularOrderUpdatedDeviceName: allOrderFromRemote
      ? asString(remote.allRegularOrderUpdatedDeviceName)
      : asString(local.allRegularOrderUpdatedDeviceName),
    folderOrderIds: folderResult.folderOrderIds,
    folderOrderUpdatedAtMs: folderOrderFromRemote
      ? asNumber(remote.folderOrderUpdatedAtMs)
      : asNumber(local.folderOrderUpdatedAtMs),
    folderOrderUpdatedDeviceName: folderOrderFromRemote
      ? asString(remote.folderOrderUpdatedDeviceName)
      : asString(local.folderOrderUpdatedDeviceName),
  };
}

export function reconcileAccountFolders(accounts, folders, helpers) {
  const h = resolveHelpers(helpers);
  const validIds = new Set((Array.isArray(folders) ? folders : [])
    .filter((folder) => !folder?.isDeleted)
    .map((folder) => h.normalizeFolderId(folder?.id)));
  const values = Array.isArray(accounts) ? accounts : [];
  return values.map((account) => {
    const normalized = h.normalizeAccountShape(account);
    const previousIds = h.normalizeFolderIdList(h.extractAccountFolderIds(normalized));
    const resolved = h.normalizeFolderIdList(
      previousIds.filter((id) => validIds.has(h.normalizeFolderId(id)))
    );
    const previousSet = new Set(previousIds.map((id) => h.normalizeFolderId(id)));
    const resolvedSet = new Set(resolved.map((id) => h.normalizeFolderId(id)));
    const folderMembershipStates = {
      ...(normalized.folderMembershipStates && typeof normalized.folderMembershipStates === "object"
        ? normalized.folderMembershipStates
        : {}),
    };
    const tombstoneAt = Math.max(
      asNumber(normalized.updatedAtMs),
      asNumber(normalized.createdAtMs)
    );
    const deviceName = asString(normalized.lastOperatedDeviceName).trim() || DEFAULT_DEVICE_NAME;
    // Match macOS setResolvedFolderIds: dropped memberships become durable tombstones
    // so an offline peer cannot re-add a folder that no longer exists.
    for (const id of previousSet) {
      if (!id || resolvedSet.has(id)) continue;
      const existing = folderMembershipStates[id] || {};
      folderMembershipStates[id] = {
        isDeleted: true,
        updatedAtMs: Math.max(asNumber(existing.updatedAtMs), tombstoneAt),
        deviceName: asString(existing.deviceName).trim() || deviceName,
      };
    }
    for (const id of resolvedSet) {
      if (!id) continue;
      const existing = folderMembershipStates[id];
      if (!existing || existing.isDeleted) {
        folderMembershipStates[id] = {
          isDeleted: false,
          updatedAtMs: Math.max(asNumber(existing?.updatedAtMs), tombstoneAt),
          deviceName: asString(existing?.deviceName).trim() || deviceName,
        };
      }
    }
    return {
      ...normalized,
      folderId: resolved[0] || null,
      folderIds: resolved,
      folderMembershipStates,
    };
  });
}

function identitySet(values, identityFn) {
  const result = new Set();
  for (const value of Array.isArray(values) ? values : []) {
    const identity = identityFn(value);
    if (identity) result.add(identity);
  }
  return result;
}

function mergePinnedViews(leftValue, rightValue, preferRight) {
  const left = leftValue && typeof leftValue === "object" && !Array.isArray(leftValue) ? leftValue : {};
  const right = rightValue && typeof rightValue === "object" && !Array.isArray(rightValue) ? rightValue : {};
  const merged = {};
  for (const key of new Set([...Object.keys(left), ...Object.keys(right)])) {
    if (Object.prototype.hasOwnProperty.call(left, key) && Object.prototype.hasOwnProperty.call(right, key)) {
      merged[key] = preferRight ? right[key] : left[key];
    } else if (Object.prototype.hasOwnProperty.call(left, key)) {
      merged[key] = left[key];
    } else {
      merged[key] = right[key];
    }
  }
  return Object.keys(merged).length > 0 ? merged : null;
}

function missingIdentities(source, target, identityFn) {
  const sourceIds = identitySet(source, identityFn);
  const targetIds = identitySet(target, identityFn);
  return Array.from(sourceIds).filter((identity) => !targetIds.has(identity));
}

export function summarizeSyncPayload(payload, helpers) {
  const h = resolveHelpers(helpers);
  const accounts = Array.isArray(payload?.accounts)
    ? payload.accounts.map(h.normalizeAccountShape)
    : [];
  const folders = Array.isArray(payload?.folders)
    ? payload.folders.map(h.normalizeFolderShape)
    : [];
  const passkeys = Array.isArray(payload?.passkeys)
    ? payload.passkeys.map(h.normalizePasskeyShape)
    : [];
  return {
    accounts: accounts.filter((item) => !item?.isPermanentlyDeleted).length,
    activeAccounts: accounts.filter((item) => !item?.isDeleted && !item?.isPermanentlyDeleted).length,
    deletedAccounts: accounts.filter((item) => Boolean(item?.isDeleted) && !item?.isPermanentlyDeleted).length,
    folders: folders.filter((item) => !item?.isPermanentlyDeleted).length,
    passkeys: passkeys.filter((item) => !item?.isPermanentlyDeleted).length,
    accountIds: identitySet(accounts, (item) => asString(item?.recordId || item?.id || item?.accountId).trim().toLowerCase()),
    folderIds: identitySet(folders, (item) => h.normalizeFolderId(item?.id)),
    passkeyIds: identitySet(passkeys, (item) => asString(item?.credentialIdB64u || item?.id).trim()),
  };
}

/**
 * Validate a merged payload before it is written locally or uploaded.
 * This is intentionally conservative: a normal merge must never lose an
 * entity that was already present locally. Remote-overwrite is allowed only
 * when the caller explicitly opts into that mode and the remote is non-empty.
 */
export function evaluateSyncSafety({ local, remote, merged, mode = "merge" }, helpers) {
  const localSummary = summarizeSyncPayload(local, helpers);
  const remoteSummary = remote == null ? null : summarizeSyncPayload(remote, helpers);
  const mergedSummary = summarizeSyncPayload(merged, helpers);
  const reasons = [];
  const h = resolveHelpers(helpers);
  const tombstoneIds = (payload, kind) => {
    const rawRecords = Array.isArray(payload?.[kind]) ? payload[kind] : [];
    const normalize = kind === "accounts"
      ? h.normalizeAccountShape
      : kind === "folders"
        ? h.normalizeFolderShape
        : h.normalizePasskeyShape;
    const records = rawRecords.map(normalize);
    return new Set(records.filter((item) => item?.isPermanentlyDeleted).map((item) => {
      if (kind === "accounts") return asString(item?.recordId || item?.id || item?.accountId).trim().toLowerCase();
      if (kind === "folders") return h.normalizeFolderId(item?.id);
      return asString(item?.credentialIdB64u || item?.id).trim();
    }).filter(Boolean));
  };
  const allIds = (payload, kind) => {
    const rawRecords = Array.isArray(payload?.[kind]) ? payload[kind] : [];
    const normalize = kind === "accounts"
      ? h.normalizeAccountShape
      : kind === "folders"
        ? h.normalizeFolderShape
        : h.normalizePasskeyShape;
    const records = rawRecords.map(normalize);
    return new Set(records.map((item) => {
      if (kind === "accounts") return asString(item?.recordId || item?.id || item?.accountId).trim().toLowerCase();
      if (kind === "folders") return h.normalizeFolderId(item?.id);
      return asString(item?.credentialIdB64u || item?.id).trim();
    }).filter(Boolean));
  };
  const mergedTombstones = {
    accounts: tombstoneIds(merged, "accounts"),
    folders: tombstoneIds(merged, "folders"),
    passkeys: tombstoneIds(merged, "passkeys"),
  };
  const mergedAllIds = {
    accounts: allIds(merged, "accounts"),
    folders: allIds(merged, "folders"),
    passkeys: allIds(merged, "passkeys"),
  };
  // 仅「云端覆盖本地」放宽：merged == 远端，本地独有墓碑按用户选择被弃用，不应拦截。
  // 「本地覆盖云端」与 merge 仍要求本地 + 远端墓碑都保留——前者也是 WebDAV 镜像上传所用模式，
  // 镜像须忠实反映删除、不能丢远端墓碑（防复活），故不可放松。
  const tombstoneSourcePayloads =
    mode === "remoteOverwriteLocal" ? [remote]
    : [local, remote];
  const requiredTombstones = { accounts: new Set(), folders: new Set(), passkeys: new Set() };
  for (const payload of tombstoneSourcePayloads) {
    if (payload == null) continue;
    for (const kind of ["accounts", "folders", "passkeys"]) {
      for (const id of tombstoneIds(payload, kind)) requiredTombstones[kind].add(id);
    }
  }
  const tombClue = (kind, ids) =>
    ids.length ? `${kind}=${ids.length}(${ids.slice(0, 4).join(",")}${ids.length > 4 ? "…" : ""})` : null;
  // 判决性诊断（1.8.6 增强）：对被丢弃的永久墓碑，区分
  //  「记录在合并结果里但 isPermanentlyDeleted 标记被清除」(unflagged)
  //  与「记录本身从合并结果消失」(absent)，并附带 mode，
  //  让下一次点击直接定位根因（合并逻辑清标记 / 记录被删 / 安全检查误报）。
  const droppedTomb = [];
  for (const kind of ["accounts", "folders", "passkeys"]) {
    const reqSet = requiredTombstones[kind];
    const mergedTombSet = mergedTombstones[kind];
    const allMergedSet = mergedAllIds[kind];
    const miss = [...reqSet].filter((id) => !mergedTombSet.has(id));
    if (!miss.length) continue;
    const unflagged = miss.filter((id) => allMergedSet.has(id));
    const absent = miss.filter((id) => !allMergedSet.has(id));
    const sample = miss.slice(0, 4).join(",");
    const tail = miss.length > 4 ? "…" : "";
    droppedTomb.push(
      `${kind}:dropped=${miss.length}(req=${reqSet.size},merged=${mergedTombSet.size},unflagged=${unflagged.length},absent=${absent.length}) sample=(${sample}${tail})`
    );
  }
  if (droppedTomb.length) reasons.push(`PERMANENT_TOMBSTONES_DROPPED[${droppedTomb.join("; ")}; mode=${mode}]`);
  const localNonEmpty = localSummary.accounts + localSummary.folders + localSummary.passkeys > 0;
  const remoteNonEmpty = Boolean(remoteSummary) && (
    remoteSummary.accounts + remoteSummary.folders + remoteSummary.passkeys > 0
  );

  if (mode === "merge") {
    if (localNonEmpty && remoteSummary && !remoteNonEmpty) {
      reasons.push("REMOTE_EMPTY_FOR_NON_EMPTY_LOCAL");
    }
    const missingAccounts = missingIdentities(
      local?.accounts,
      merged?.accounts,
      (item) => asString(item?.recordId || item?.id || item?.accountId).trim().toLowerCase()
    );
    const missingFolders = missingIdentities(
      local?.folders,
      merged?.folders,
      (item) => asString(item?.id).trim().toLowerCase()
    );
    const missingPasskeys = missingIdentities(
      local?.passkeys,
      merged?.passkeys,
      (item) => asString(item?.credentialIdB64u || item?.id).trim()
    );
    if (missingAccounts.length > 0) reasons.push(`LOCAL_ACCOUNTS_DROPPED[${tombClue("accounts", missingAccounts)}]`);
    if (missingFolders.length > 0) reasons.push(`LOCAL_FOLDERS_DROPPED[${tombClue("folders", missingFolders)}]`);
    if (missingPasskeys.length > 0) reasons.push(`LOCAL_PASSKEYS_DROPPED[${tombClue("passkeys", missingPasskeys)}]`);
    const missingRemoteAccounts = missingIdentities(
      remote?.accounts,
      merged?.accounts,
      (item) => asString(item?.recordId || item?.id || item?.accountId).trim().toLowerCase()
    );
    const missingRemoteFolders = missingIdentities(
      remote?.folders,
      merged?.folders,
      (item) => asString(item?.id).trim().toLowerCase()
    );
    const missingRemotePasskeys = missingIdentities(
      remote?.passkeys,
      merged?.passkeys,
      (item) => asString(item?.credentialIdB64u || item?.id).trim()
    );
    if (missingRemoteAccounts.length > 0) reasons.push(`REMOTE_ACCOUNTS_DROPPED[${tombClue("accounts", missingRemoteAccounts)}]`);
    if (missingRemoteFolders.length > 0) reasons.push(`REMOTE_FOLDERS_DROPPED[${tombClue("folders", missingRemoteFolders)}]`);
    if (missingRemotePasskeys.length > 0) reasons.push(`REMOTE_PASSKEYS_DROPPED[${tombClue("passkeys", missingRemotePasskeys)}]`);
    return {
      safe: reasons.length === 0,
      reasons,
      local: { ...localSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined },
      remote: remoteSummary
        ? { ...remoteSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined }
        : null,
      merged: { ...mergedSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined },
    };
  }

  if (mode === "remoteOverwriteLocal") {
    if (!remoteNonEmpty && localNonEmpty) reasons.push("REMOTE_EMPTY_FOR_NON_EMPTY_LOCAL");
    return {
      safe: reasons.length === 0,
      reasons,
      local: { ...localSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined },
      remote: remoteSummary
        ? { ...remoteSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined }
        : null,
      merged: { ...mergedSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined },
    };
  }

  return {
    safe: reasons.length === 0,
    reasons,
    local: { ...localSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined },
    remote: remoteSummary
      ? { ...remoteSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined }
      : null,
    merged: { ...mergedSummary, accountIds: undefined, folderIds: undefined, passkeyIds: undefined },
  };
}

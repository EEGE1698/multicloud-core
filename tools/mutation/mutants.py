M='src/model.rs'; D='src/sync/decision.rs'; P='src/sync/pair.rs'; H='src/sync/hub.rs'
R='src/sync/retention.rs'; Q='src/sync/round.rs'; B='src/net/bwlimit.rs'
XE='tests/common/exec.rs'; XF='tests/common/fake_store.rs'; XH='tests/common/hub_world.rs'

MUTANTS = [
 # ---------------- model ----------------
 dict(id='M1', file=M, old='self.mtime.abs_diff(other.mtime) <= MTIME_TOLERANCE_SECS as u64', new='self.mtime.abs_diff(other.mtime) < MTIME_TOLERANCE_SECS as u64', why='mtime 容差邊界差一'),
 dict(id='M2', file=M, old='''        if self.size != other.size {
            return Match::Different;
        }''', new='', why='大小不同不再直接判不同'),
 dict(id='M3', file=M, old='if a.digest != b.digest {', new='if a.digest == b.digest {', why='雜湊相等判反'),
 dict(id='M4', file=M, old='''                looks_same: self.mtime_close(other),''', new='''                looks_same: true,''', why='沒共同雜湊時一律當時間吻合'),
 dict(id='M5', file=M, old='let salt = (kind as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);', new='let salt = 0u64;', why='摘要不分種類'),
 dict(id='M6', file=M, old='if let Some(b) = other.hashes.iter().find(|b| b.kind == a.kind) {', new='if let Some(b) = other.hashes.first() {', why='不同種類的雜湊互比'),
 dict(id='M7', file=M, old='self.hashes.retain(|h| h.kind != kind);', new='self.hashes.retain(|h| h.kind == kind);', why='with_hash 清掉了別種雜湊而不是同種'),
 dict(id='M8', file=M, old='''                common = true;
            }''', new='''            }''', why='有共同雜湊卻不算（Same 變 Uncertain）'),
 # ---------------- decision ----------------
 dict(id='D1', file=D, old='(true, false) => Action::UploadLocalKeepRemoteOld,', new='(true, false) => Action::DownloadRemoteRecycleLocalOld,', why='本機改了卻下載覆蓋本機'),
 dict(id='D2', file=D, old='(false, true) => Action::DownloadRemoteRecycleLocalOld,', new='(false, true) => Action::UploadLocalKeepRemoteOld,', why='雲端改了卻上傳覆蓋雲端'),
 dict(id='D3', file=D, old='Rel::Same => Action::UpdateBaselineOnly,', new='Rel::Same => Action::None,', why='兩邊改成一樣卻不更新基準'),
 dict(id='D4', file=D, old='Rel::Different => Action::Problem(Problem::BothChangedDiffer),', new='Rel::Different => Action::UpdateBaselineOnly,', why='雙邊都改且不同，卻靜默當作相同'),
 dict(id='D5', file=D, old='''                    Rel::Unknown => Action::Problem(Problem::HashUncertain),
                },
            }
        }
        // ---- 有基準，雲端沒了 ----''', new='''                    Rel::Unknown => Action::UpdateBaselineOnly,
                },
            }
        }
        // ---- 有基準，雲端沒了 ----''', why='雙邊都改、看不出是否相同，卻當作相同'),
 dict(id='D6', file=D, old='Action::ReuploadLocalOverDelete // 一邊刪一邊改，改的贏', new='Action::RecycleLocal // 一邊刪一邊改，改的贏', why='雲端刪了、本機改了，改的被回收（刪除贏過修改）'),
 dict(id='D7', file=D, old='''            } else {
                Action::RecycleLocal
            }''', new='''            } else {
                Action::None
            }''', why='雲端刪除不傳到本機'),
 dict(id='D8', file=D, old='''            if changed(&base.remote, r) {
                Action::RedownloadRemoteOverDelete''', new='''            if changed(&base.remote, r) {
                Action::RecycleRemote''', why='本機刪了、雲端改了，改的被回收'),
 dict(id='D9', file=D, old='(Some(_), None, None) => Action::DropBaseline,', new='(Some(_), None, None) => Action::None,', why='兩邊都沒了卻不清基準'),
 dict(id='D10', file=D, old='Rel::Different => Action::Problem(Problem::NoBaselineDiffer),', new='Rel::Different => Action::PairSetBaseline,', why='無基準且內容不同，卻直接配對'),
 dict(id='D11', file=D, old='(None, Some(_), None) => Action::UploadNew,', new='(None, Some(_), None) => Action::None,', why='本機新檔不上傳'),
 dict(id='D12', file=D, old='(None, None, Some(_)) => Action::DownloadNew,', new='(None, None, Some(_)) => Action::None,', why='雲端新檔不下載'),
 dict(id='D13', file=D, old='Match::Uncertain { looks_same } => !looks_same,', new='Match::Uncertain { looks_same: _ } => false,', why='判斷不了就當沒變（不安全方向）'),
 dict(id='D14', file=D, old='Match::Uncertain { looks_same: true } => Rel::Same,', new='Match::Uncertain { looks_same: true } => Rel::Unknown,', why='大小時間吻合卻不當作相同'),
 dict(id='D15', file=D, old='''        Match::Same => false,
        Match::Different => true,''', new='''        Match::Same => false,
        Match::Different => false,''', why='確定不同卻當沒變'),
 dict(id='D16', file=D, old='''        (Some(base), Some(l), None) => {
            if changed(&base.local, l) {''', new='''        (Some(base), Some(l), None) => {
            if changed(&base.remote, l) {''', why='本機判斷拿雲端那側的基準'),
 dict(id='D17', file=D, old='match (changed(&base.local, l), changed(&base.remote, r)) {', new='match (changed(&base.remote, l), changed(&base.local, r)) {', why='兩側基準對調'),
 dict(id='D18', file=D, old='''        (None, Some(l), Some(r)) => match rel(l, r) {
            Rel::Same => Action::PairSetBaseline,''', new='''        (None, Some(l), Some(r)) => match rel(l, r) {
            Rel::Same => Action::None,''', why='無基準且相同卻不建立基準'),
 # ---------------- retention ----------------
 dict(id='R1', file=R, old='Some(d) => d >= retention.secs(),', new='Some(d) => d > retention.secs(),', why='保留期邊界差一秒'),
 dict(id='R2', file=R, old='''            Some(d) => d >= retention.secs(),
            None => false,''', new='''            Some(d) => d >= retention.secs(),
            None => true,''', why='時鐘倒退算到期'),
 dict(id='R3', file=R, old='RetentionUnit::Hours => 3_600,', new='RetentionUnit::Hours => 60,', why='小時換算錯'),
 dict(id='R4', file=R, old='''    match verified_at {
        None => false,''', new='''    match verified_at {
        None => true,''', why='沒驗證過也算到期'),
 dict(id='R5', file=R, old='self.amount as i64 * per_unit', new='self.amount as i64 + per_unit', why='保留期乘改成加'),
 dict(id='R6', file=R, old='RetentionUnit::Days => 86_400,', new='RetentionUnit::Days => 3_600,', why='天換算錯'),
 # ---------------- hub ----------------
 dict(id='H1', file=H, old='''    verify_copy(local, cloud_a, Side::A)?;
    verify_copy(local, cloud_b, Side::B)''', new='''    verify_copy(local, cloud_a, Side::A)?;
    let _ = cloud_b;
    Ok(())''', why='只驗證雲 A，不驗證雲 B'),
 dict(id='H2', file=H, old='Match::Uncertain { .. } => CloudProblem::Unverifiable,', new='Match::Uncertain { .. } => return Ok(()),', why='無法確認（沒雜湊）也算驗證通過'),
 dict(id='H3', file=H, old='Match::Different => CloudProblem::Different,', new='Match::Different => return Ok(()),', why='內容不同也算驗證通過'),
 dict(id='H4', file=H, old='None => CloudProblem::Missing,', new='None => return Ok(()),', why='雲端沒有這個檔也算驗證通過'),
 dict(id='H5', file=H, old='''        if state != Some(HubState::OnLocal) {
            return Err(MoveRefused::WrongState(state));
        }
        let l = local.ok_or(MoveRefused::LocalMissing)?;
        verify_clouds(l, cloud_a, cloud_b)?;

        let entry''', new='''        let l = local.ok_or(MoveRefused::LocalMissing)?;
        verify_clouds(l, cloud_a, cloud_b)?;

        let entry''', why='begin 不檢查目前狀態'),
 dict(id='H6', file=H, old='''        self.journal
            .put(path, entry)
            .map_err(MoveRefused::Journal)?;''', new='''        let _ = self.journal.put(path, entry);''', why='「移出中」寫日誌失敗被吞掉（仍發證明）'),
 dict(id='H7', file=H, old='''            verified: cur.and_then(|e| e.verified),
            expect: Some(l.clone()),''', new='''            verified: cur.and_then(|e| e.verified),
            expect: None,''', why='日誌沒記移出時驗證過的內容'),
 dict(id='H8', file=H, old='''        if self.state(path) == Some(HubState::MovingOut) {
            return Err(HubError::MoveInProgress);
        }
        self.journal.put(path, entry)?;''', new='''        self.journal.put(path, entry)?;''', why='效果可以洗掉「移出中」'),
 dict(id='H9', file=H, old='HubEffect::Touch => HubEntry::fresh(HubState::OnLocal),', new='HubEffect::Touch => HubEntry::fresh(HubState::Deleted),', why='Touch 記成已刪除'),
 dict(id='H10', file=H, old='HubEffect::MarkDeleted => HubEntry::fresh(HubState::Deleted),', new='HubEffect::MarkDeleted => HubEntry::fresh(HubState::OnLocal),', why='MarkDeleted 記成在本機'),
 dict(id='H11', file=H, old='let keep = e.verified.as_ref().is_some_and(|v| &v.fp == local_fp);', new='let keep = false;', why='每次都重新起算保留期（永遠往後推）'),
 dict(id='H12', file=H, old='let keep = e.verified.as_ref().is_some_and(|v| &v.fp == local_fp);', new='let keep = e.verified.is_some();', why='內容變了不重新起算'),
 dict(id='H13', file=H, old='}) => &v.fp == local_fp && elapsed(Some(v.at), now, retention),', new='}) => elapsed(Some(v.at), now, retention),', why='本機內容變了，舊驗證仍算數'),
 dict(id='H14', file=H, old='''                    HubEntry {
                        state: HubState::MovedOut,
                        ..e
                    },''', new='''                    HubEntry {
                        state: HubState::OnLocal,
                        ..e
                    },''', why='完成移出卻記成在本機'),
 dict(id='H15', file=H, old='self.journal.put(path, HubEntry::fresh(HubState::OnLocal))?;', new='self.journal.put(path, HubEntry { state: HubState::OnLocal, ..e })?;', why='退回時舊驗證沒有作廢'),
 dict(id='H16', file=H, old='''                if verify_clouds(l, obs.cloud_a, obs.cloud_b).is_ok() {
                    RecoveryPlan::ResumeMoveOut''', new='''                if true {
                    RecoveryPlan::ResumeMoveOut''', why='復原時不複驗就續做移出'),
 dict(id='H17', file=H, old='''                    content_found: obs.cloud_a.is_some()
                        || obs.cloud_b.is_some()
                        || obs.recycled_copy_exists,''', new='''                    content_found: true,''', why='哪裡都找不到卻不告警'),
 dict(id='H18', file=H, old='(Some(c), Some(e)) => e.compare(c) == Match::Same,', new='(Some(_), Some(_)) => true,', why='雲端與驗證過的內容是否一致，永遠回報一致'),
 dict(id='H19', file=H, old='''        let l = local.ok_or(MoveRefused::LocalMissing)?;
        verify_clouds(l, cloud_a, cloud_b)?;
        Ok(MoveProof {''', new='''        let l = local.ok_or(MoveRefused::LocalMissing)?;
        let _ = (cloud_a, cloud_b);
        Ok(MoveProof {''', why='resume 不複驗'),
 dict(id='H20', file=H, old='self.journal.paths_in(HubState::MovingOut)', new='self.journal.paths_in(HubState::MovedOut)', why='找「移出中」找成「已移出」'),
 dict(id='H21', file=H, old='.filter(|(_, e)| e.state == state)', new='.filter(|(_, e)| e.state != state)', why='paths_in 判反'),
 dict(id='H22', file=H, old='''        let state = self.state(path);
        if state != Some(HubState::MovingOut) {
            return Err(MoveRefused::WrongState(state));
        }''', new='''        let state = self.state(path);
        if state == Some(HubState::MovedOut) {
            return Err(MoveRefused::WrongState(state));
        }''', why='resume 不檢查是否在移出中'),
 # ---------------- pair ----------------
 dict(id='P1', file=P, old='''    if recorded == Some(HubState::MovingOut) {
        return plain(Action::None);
    }''', new='', why='移出中被當成可以動作'),
 dict(id='P2', file=P, old='HubState::MovedOut => return plain(Action::None),', new='HubState::MovedOut => HubEffect::MarkDeleted,', why='已移出被當成使用者刪除'),
 dict(id='P3', file=P, old='Action::RecycleLocal => HubEffect::MarkDeleted,', new='Action::RecycleLocal => HubEffect::None,', why='雲端刪除不通知另一朵雲'),
 dict(id='P4', file=P, old='''            // 已移出之後雲端這份也不見了＝有人在雲端刪了它。
            _ => HubEffect::MarkDeleted,''', new='''            // 已移出之後雲端這份也不見了＝有人在雲端刪了它。
            _ => HubEffect::None,''', why='已移出後雲端被刪，不通知另一朵雲'),
 dict(id='P5', file=P, old='let needs_fix = local.is_some() && recorded != Some(HubState::OnLocal);', new='let needs_fix = false;', why='紀錄與實況不符不校正'),
 dict(id='P6', file=P, old='| Action::DownloadNew => HubEffect::Touch,', new='| Action::DownloadNew => HubEffect::None,', why='傳輸後不重設樞紐紀錄'),
 dict(id='P7', file=P, old='''    if kind == PairKind::Plain {
        return plain(action);
    }''', new='''    if kind == PairKind::Hub {
        return plain(action);
    }''', why='樞紐組不問樞紐、一般組卻問'),
 dict(id='P8', file=P, old='Action::Problem(_) => HubEffect::None,', new='Action::Problem(_) => HubEffect::Touch,', why='問題項目也改樞紐紀錄'),
 dict(id='P9', file=P, old='''            // 另一朵雲已刪，這是傳遞，狀態已記過。
            HubState::Deleted => HubEffect::None,''', new='''            // 另一朵雲已刪，這是傳遞，狀態已記過。
            HubState::Deleted => HubEffect::Touch,''', why='傳遞刪除時把狀態洗成在本機'),
 # ---------------- round ----------------
 dict(id='Q1', file=Q, old='''        ScanOutcome::Failed(e) => return Err(Abort::LocalScanFailed(e.clone())),''', new='''        ScanOutcome::Failed(_) => {
            static EMPTY: Snapshot = Snapshot {
                entries: BTreeMap::new(),
                ambiguous: BTreeSet::new(),
            };
            &EMPTY
        }''', why='本機掃描失敗被當成空資料夾'),
 dict(id='Q2', file=Q, old='''        ScanOutcome::Failed(e) => return Err(Abort::RemoteScanFailed(e.clone())),''', new='''        ScanOutcome::Failed(_) => {
            static EMPTY: Snapshot = Snapshot {
                entries: BTreeMap::new(),
                ambiguous: BTreeSet::new(),
            };
            &EMPTY
        }''', why='雲端掃描失敗被當成空'),
 dict(id='Q3', file=Q, old='out.sort_by_key(|x| rank(&x.decision.action)); // 穩定排序，同級維持路徑順序', new='', why='不排序'),
 dict(id='Q4', file=Q, old='Action::RecycleLocal | Action::RecycleRemote => 2,', new='Action::RecycleLocal | Action::RecycleRemote => 0,', why='回收排在傳輸前'),
 dict(id='Q5', file=Q, old='Action::Problem(_) => 3,', new='Action::Problem(_) => 0,', why='問題項目排在最前'),
 dict(id='Q6', file=Q, old='''let mut paths: BTreeSet<&str> = baselines.keys().map(String::as_str).collect();''', new='''let mut paths: BTreeSet<&str> = BTreeSet::new();''', why='只有基準的路徑被忽略'),
 dict(id='Q7', file=Q, old='''        .chain(r.entries.keys())
''', new='', why='只有雲端有的路徑被忽略'),
 dict(id='Q8', file=Q, old='if d.action == Action::None && d.effect == HubEffect::None {', new='if d.action == Action::None {', why='只有樞紐校正的項目被丟掉'),
 dict(id='Q9', file=Q, old='seen_hub: hub.state(p),', new='seen_hub: None,', why='前提沒記樞紐狀態'),
 dict(id='Q10', file=Q, old='seen_local: l.get(p).cloned(),', new='seen_local: r.get(p).cloned(),', why='前提的本機側記成雲端'),
 dict(id='Q11', file=Q, old='''        .keys()
        .chain(l.ambiguous.iter())''', new='''        .keys()
        .take(0)
        .chain(l.ambiguous.iter())''', why='只有本機有的路徑被忽略'),
 # ---------------- bwlimit ----------------
 dict(id='B1', file=B, old='let min_of = |f: fn(&Rate) -> Option<u64>| layers.iter().filter_map(f).min();', new='let min_of = |f: fn(&Rate) -> Option<u64>| layers.iter().filter_map(f).max();', why='三層取最寬而不是最嚴'),
 dict(id='B2', file=B, old='''    if temp_unlimited {
        return Rate::UNLIMITED;
    }''', new='''    if !temp_unlimited {
        return Rate::UNLIMITED;
    }''', why='暫時不限速判反'),
 dict(id='B3', file=B, old='let ago = (now - start).rem_euclid(WEEK_MINUTES); // 0＝剛好此刻起算', new='let ago = (start - now).rem_euclid(WEEK_MINUTES); // 0＝剛好此刻起算', why='往回找變成往後找'),
 dict(id='B4', file=B, old='Some(b) => format!("{}B", b),', new='Some(b) => format!("{}", b),', why='rclone 速率少 B 後綴（會被當 KiB）'),
 dict(id='B5', file=B, old='pub const BYTES_PER_MB: u64 = 1_048_576;', new='pub const BYTES_PER_MB: u64 = 1_000_000;', why='MB 換算錯'),
 dict(id='B6', file=B, old='DaySet(0b0001_1111) // 一~五', new='DaySet(0b0011_1111) // 一~五', why='平日含週六'),
 dict(id='B7', file=B, old='''            for d in 0..7u8 {
                if !s.days.has(Weekday(d)) {''', new='''            for d in 0..1u8 {
                if !s.days.has(Weekday(d)) {''', why='只看週一的時段'),
 dict(id='B8', file=B, old='layers.extend(account_layer);', new='', why='帳號層限速被忽略'),
 dict(id='B9', file=B, old='up: min_of(|r| r.up),', new='up: min_of(|r| r.down),', why='上傳取到下載的值'),
 dict(id='B10', file=B, old='''    if value == 0.0 {
        return Ok(None);
    }''', new='', why='輸入 0 不再是不限'),
 dict(id='B11', file=B, old='Ok(Some((bytes.round() as u64).max(MIN_BYTES_PER_SEC)))', new='Ok(Some(bytes.round() as u64))', why='小數值沒有抬到下限（會變 0＝不限）'),
 dict(id='B12', file=B, old='if bytes > MAX_BYTES_PER_SEC as f64 {', new='if bytes >= MAX_BYTES_PER_SEC as f64 {', why='上限邊界差一'),
 dict(id='B13', file=B, old='Some(x) if x > MAX_BYTES_PER_SEC => None,', new='Some(x) if x >= MAX_BYTES_PER_SEC => None,', why='from_bytes 上限邊界差一'),
 dict(id='B14', file=B, old='None | Some(0) => None,', new='None => None,', why='位元組數 0 變成 1 KiB/s'),
 dict(id='B15', file=B, old='NonZeroU32::new(b.min(u32::MAX as u64) as u32)', new='NonZeroU32::new(b as u32)', why='rqbit 超過 u32 被截斷'),
 dict(id='B16', file=B, old='self.down.map(|b| b.to_string())', new='self.up.map(|b| b.to_string())', why='yt-dlp 用了上傳速率'),
 dict(id='B17', file=B, old='v.map(|b| b as i64).unwrap_or(0)', new='v.map(|b| b as i64).unwrap_or(-1)', why='BaiduPCS 不限回 -1'),
 dict(id='B18', file=B, old='(n < 7).then_some(Weekday(n))', new='(n <= 7).then_some(Weekday(n))', why='星期可以是 7'),
 dict(id='B19', file=B, old='(minutes < 1440).then_some(MinuteOfDay(minutes))', new='(minutes <= 1440).then_some(MinuteOfDay(minutes))', why='分鐘可以是 1440'),
 dict(id='B20', file=B, old='                if a.start == b.start {', new='                if false && a.start == b.start {', why='不檢查重複起點'),
 dict(id='B21', file=B, old='''        if days.is_empty() {
            return Err(TimetableError::EmptyDays);
        }''', new='', why='不檢查空星期集合'),
 dict(id='B22', file=B, old='best.map(|(_, r)| r).unwrap_or(Rate::UNLIMITED)', new='best.map(|(_, r)| r).unwrap_or(Rate::from_bytes(Some(1024), Some(1024)))', why='空時段表變成限速'),
 dict(id='B23', file=B, old='DaySet(0b0110_0000) // 六、日', new='DaySet(0b0100_0000) // 六、日', why='週末少了週六'),
 dict(id='B24', file=B, old='.fold(0u8, |m, d| m | (1 << d.0))', new='.fold(0u8, |m, d| m & (1 << d.0))', why='DaySet::of 用 AND'),
 # ---------------- 測試用的執行器與假後端（確認測試對執行器的錯誤有反應）----------------
 dict(id='X1', file=XE, old='''    ctx.intents.open.remove(&key);
    Ok(if up {''', new='''    Ok(if up {''', why='執行器：成功後不結案傳輸意圖'),
 dict(id='X2', file=XE, old='if src_fp.compare(&staged_fp) == Match::Different {', new='if src_fp.compare(&staged_fp) == Match::Same {', why='執行器：驗證判反'),
 dict(id='X3', file=XE, old='''    ck(f, dst.recycle(path, seen_dst))?;
    match dst.commit(&id, path) {''', new='''    let _ = seen_dst;
    match dst.commit(&id, path) {''', why='執行器：覆寫前不把舊版進回收'),
 dict(id='X4', file=XE, old='let roll_forward = cur.is_none() && sfp.compare(&intent.expected) == Match::Same;', new='let roll_forward = cur.is_none();', why='執行器：收拾意圖時不驗證暫存檔就往前做完'),
 dict(id='X5', file=XE, old='''            step(f, "baseline write")?;
            let (local, remote) = verified.expect("傳輸動作一定有驗證結果");''', new='''            step(f, "baseline write")?;
            ctx.log.push(String::new());
            let (local, remote) = verified.expect("傳輸動作一定有驗證結果");''', why='（對照：無害的改動，應該存活）'),
 dict(id='X6', file=XE, old='''    // 3. 樞紐效果（先於基準）。
    if let Some(h) = ctx.hub.as_mut() {
        ck(f, h.apply_effect(path, p.decision.effect))?;
    }''', new='', why='執行器：不套用樞紐效果'),
 dict(id='X7', file=XF, old='''            Some(cur) if &cur == proof.fingerprint() => {''', new='''            Some(_cur) => {''', why='假後端：釋放前不複查指紋'),
 dict(id='X8', file=XF, old='''        if self.resolve(path).is_some() {
            return Err(StoreError::AlreadyExists);
        }''', new='', why='假後端：commit 不擋已存在的檔案（會覆蓋使用者新建的檔）'),
 dict(id='X9', file=XF, old='''        if !self.ignore_expect {''', new='''        if false {''', why='假後端：回收不是條件式'),
 dict(id='X10', file=XH, old='''            if pending.contains(&p) || self.hub.state(&p) != Some(HubState::OnLocal) {''', new='''            if self.hub.state(&p) != Some(HubState::OnLocal) {''', why='驅動方：有待辦的路徑也移出'),
 dict(id='X11', file=XH, old='''                RecoveryPlan::Revert => {
                    soft(&f, &mut self.log, self.hub.revert_move_out(&p))?;
                }''', new='''                RecoveryPlan::Revert => {}''', why='驅動方：復原的「退回」不執行'),
 dict(id='X12', file=XH, old='''                RecoveryPlan::MarkMovedOut { content_found, .. } => {''', new='''                RecoveryPlan::MarkMovedOut { content_found: _, .. } => {
                    let content_found = true;''', why='驅動方：找不到內容也不告警'),
]

MUTANTS += [
 dict(id='D19', file=D, old='''        (Some(base), None, Some(r)) => {
            if changed(&base.remote, r) {''', new='''        (Some(base), None, Some(r)) => {
            if changed(&base.local, r) {''', why='雲端判斷拿本機那側的基準（本機刪除的列）'),
 dict(id='X13', file=XE, old='let roll_forward = cur.is_none() && sfp.compare(&intent.expected) == Match::Same;', new='let roll_forward = false;', why='收拾意圖時從不往前做完（一律丟掉暫存檔）'),
 dict(id='X15', file=XE, old='let roll_forward = cur.is_none() && sfp.compare(&intent.expected) == Match::Same;', new='let roll_forward = sfp.compare(&intent.expected) == Match::Same;', why='收拾意圖時不看正式路徑是否已被占用'),
]

# 第二輪掃描加的：每一個都對應一個實際發現的缺陷或一條被鎖住的性質。
MUTANTS += [
 dict(id='W1', file=B, old='(hour < 24 && minute < 60).then(|| MinuteOfDay(hour * 60 + minute))', new='(hour < 24 && minute < 60).then_some(MinuteOfDay(hour * 60 + minute))', why='MinuteOfDay::hm 先算再判斷（小時很大時溢位 panic）'),
 dict(id='W2', file=H, old='#[derive(Debug, PartialEq, Eq)]\npub struct MoveProof {', new='#[derive(Debug, Clone, PartialEq, Eq)]\npub struct MoveProof {', why='移出證明可以複製（只有 compile_fail 文件測試擋得住）'),
 dict(id='R7', file=R, old='Some(t) => match now.checked_sub(t) {', new='Some(t) => match Some(now.saturating_sub(t)) {', why='保留期差值溢位時改成飽和（遠未來也算到期）'),
 dict(id='R8', file=R, old='Some(t) => match now.checked_sub(t) {', new='Some(t) => match Some(now.wrapping_sub(t)) {', why='保留期差值溢位時改成繞回（時鐘倒退可能變成到期）'),
]

# ---------------------------------------------------------------------------
# 第三輪：新加的三道保險（檔名與碰撞、保險絲、二次確認、守門員）與支撐它們的規劃／列表改動。
# 帶「（冗餘）」的是多給的一層防線：另一層已擋住時從外面看不出差別，要靠直接測這一層的單元測試才抓得到。
# ---------------------------------------------------------------------------
N='src/names.rs'; BR='src/sync/breaker.rs'; CF='src/sync/confirm.rs'; G='src/sync/guard.rs'; S='src/store.rs'

MUTANTS += [
 # ---------------- names：檔名 ----------------
 dict(id='N1', file=N, old=r'''(ch as u32) < 32 ||''', new=r'''(ch as u32) <= 32 ||''', why='控制字元上界差一（空白被當成非法字元）'),
 dict(id='N2', file=N, old=r'''(ch as u32) < 32 ||''', new=r'''(ch as u32) < 31 ||''', why='控制字元上界少一（0x1F 放行）'),
 dict(id='N3', file=N, old=r'''| '?' | '*')''', new=r'''| '?')''', why='星號不再是非法字元'),
 dict(id='N4', file=N, old=r'''matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*')''', new=r'''matches!(ch, '<' | '>' | '"' | '\\' | '|' | '?' | '*')''', why='冒號不再是非法字元（會變成 NTFS 資料流）'),
 dict(id='N5', file=N, old=r'''matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*')''', new=r'''matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')''', why='反斜線不再是非法字元（名字裡的反斜線會被當成路徑分隔）'),
 dict(id='N6', file=N, old=r'''matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*')''', new=r'''matches!(ch, '<' | '>' | ':' | '\\' | '|' | '?' | '*')''', why='雙引號不再是非法字元'),
 dict(id='N7', file=N, old=r'''c.ends_with('.') || c.ends_with(' ')''', new=r'''c.ends_with('.')''', why='結尾空白放行（Windows 會默默去掉）'),
 dict(id='N8', file=N, old=r'''c.ends_with('.') || c.ends_with(' ')''', new=r'''c.ends_with(' ')''', why='結尾的點放行（Windows 會默默去掉）'),
 dict(id='N9', file=N, old=r'''"CON" | "PRN" | "AUX" | "NUL"''', new=r'''"CON" | "PRN" | "NUL"''', why='AUX 不再是保留名'),
 dict(id='N10', file=N, old=r'''let stem = component.split('.').next().unwrap_or("");''', new=r'''let stem = component;''', why='保留名後面接副檔名就放行（NUL.txt）'),
 dict(id='N11', file=N, old=r'''let stem = stem.trim_end_matches(' ');''', new=r'''let stem = stem;''', why='保留名結尾空白放行（"NUL .txt"）'),
 dict(id='N12', file=N, old=r'''let up: String = stem.chars().flat_map(char::to_uppercase).collect();''', new=r'''let up: String = stem.to_string();''', why='保留名分大小寫（con 放行）'),
 dict(id='N13', file=N, old=r'''let digit = up.strip_prefix("COM").or_else(|| up.strip_prefix("LPT"));''', new=r'''let digit = up.strip_prefix("COM");''', why='LPT1–9 不再是保留名'),
 dict(id='N14', file=N, old=r'''(Some('1'..='9' | '¹' | '²' | '³'), None)''', new=r'''(Some('0'..='9' | '¹' | '²' | '³'), None)''', why='COM0／LPT0 被當成保留名（文件沒列）'),
 dict(id='N15', file=N, old=r'''(Some('1'..='9' | '¹' | '²' | '³'), None)''', new=r'''(Some('1'..='9' | '¹' | '²'), None)''', why='上標 ³ 的 COM³／LPT³ 放行'),
 dict(id='N16', file=N, old=r'''(Some('1'..='9' | '¹' | '²' | '³'), None)''', new=r'''(Some('1'..='9' | '¹' | '²' | '³'), _)''', why='COM10 之類（多一位數字）被當成保留名'),
 dict(id='N17', file=N, old=r'''if utf16_len(c) > MAX_COMPONENT_UTF16 {''', new=r'''if utf16_len(c) >= MAX_COMPONENT_UTF16 {''', why='單層 255 上限差一'),
 dict(id='N18', file=N, old=r'''if utf16_len(c) > MAX_COMPONENT_UTF16 {''', new=r'''if c.chars().count() > MAX_COMPONENT_UTF16 {''', why='單層長度算字元數而不是 UTF-16 單位（emoji 低估一半）'),
 dict(id='N19', file=N, old=r'''let effective = utf16_len(path) - last_len + last_len.max(staging);''', new=r'''let effective = utf16_len(path);''', why='總長度不把暫存檔名算進去'),
 dict(id='N20', file=N, old=r'''last_len.max(staging)''', new=r'''last_len.min(staging)''', why='暫存檔名長度取小而不是取大'),
 dict(id='N21', file=N, old=r'''let total = root_len_utf16.saturating_add(1).saturating_add(effective);''', new=r'''let total = root_len_utf16 + 1 + effective;''', why='根目錄長度極端時溢位 panic'),
 dict(id='N22', file=N, old=r'''let total = root_len_utf16.saturating_add(1).saturating_add(effective);''', new=r'''let total = root_len_utf16.saturating_add(effective);''', why='總長度漏算根目錄與路徑之間的分隔'),
 dict(id='N23', file=N, old=r'''if total > MAX_PATH_UTF16 {''', new=r'''if total >= MAX_PATH_UTF16 {''', why='MAX_PATH 上限差一'),
 dict(id='N24', file=N, old=r'''pub const MAX_PATH_UTF16: usize = 259;''', new=r'''pub const MAX_PATH_UTF16: usize = 260;''', why='MAX_PATH 忘了扣結尾的 NUL'),
 # ---------------- names：碰撞 ----------------
 dict(id='N25', file=N, old='''    s.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()''', new='''    s.chars().flat_map(char::to_lowercase).collect()''', why='比對只轉小寫（漏掉 ς／σ 這類組合）'),
 dict(id='N26', file=N, old='''    s.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()''', new='''    s.chars().flat_map(char::to_uppercase).collect()''', why='比對只轉大寫（漏掉開爾文符號這類只在小寫化後才相同的組合）'),
 dict(id='N27', file=N, old='''.map(move |(i, _)| &path[..i])''', new='''.map(move |(i, _)| &path[..=i])''', why='前綴含到斜線（資料夾與同名檔案對不上）'),
 dict(id='N28', file=N, old='''g.spellings.len() >= 2 || (g.as_file && g.as_dir)''', new='''g.spellings.len() > 2 || (g.as_file && g.as_dir)''', why='只有兩種寫法時不算碰撞'),
 dict(id='N29', file=N, old='''g.spellings.len() >= 2 || (g.as_file && g.as_dir)''', new='''g.spellings.len() >= 2''', why='檔案與資料夾同名不算碰撞'),
 dict(id='N30', file=N, old='''g.spellings.len() >= 2 || (g.as_file && g.as_dir)''', new='''(g.as_file && g.as_dir)''', why='只差大小寫不算碰撞'),
 dict(id='N31', file=N, old='''g.as_file = true;''', new='''g.as_dir = true;''', why='最後一層也被記成資料夾（檔案對資料夾的碰撞抓不到）'),
 dict(id='N32', file=N, old='''g.as_dir = true;''', new='''g.as_file = true;''', why='中間層也被記成檔案（檔案對資料夾的碰撞抓不到）'),
 dict(id='N33', file=N, old='''.filter(|p| prefixes(p).any(|pre| bad.contains(pre)))''', new='''.filter(|p| bad.contains(*p))''', why='只看整條路徑，資料夾那一層的碰撞抓不到'),
 dict(id='N34', file=N, old='''.flat_map(|g| g.spellings.iter().copied())''', new='''.flat_map(|g| g.spellings.iter().copied().skip(1))''', why='一組碰撞的第一個成員不被挑出來'),
 dict(id='N35', file=N, old='''groups.entry(fold(pre)).or_default()''', new='''groups.entry(pre.to_string()).or_default()''', why='分組不折疊大小寫'),
 # ---------------- breaker ----------------
 dict(id='BR1', file=BR, old='''        if snap.is_ambiguous(path) {
            continue;
        }
''', new='', why='同名多份的路徑被算成「消失」'),
 dict(id='BR2', file=BR, old='''if side == Side::Local && kind == PairKind::Hub && expected_absent(hub.state(path)) {''', new='''if side == Side::Remote && kind == PairKind::Hub && expected_absent(hub.state(path)) {''', why='「本機該不在」套用到雲端那一側'),
 dict(id='BR3', file=BR, old='''if side == Side::Local && kind == PairKind::Hub && expected_absent(hub.state(path)) {''', new='''if side == Side::Local && expected_absent(hub.state(path)) {''', why='一般組也套用樞紐的「本機該不在」'),
 dict(id='BR4', file=BR, old='''Some(HubState::MovingOut | HubState::MovedOut | HubState::Deleted)''', new='''Some(HubState::MovingOut | HubState::MovedOut)''', why='「已刪除」的本機缺席被算成消失'),
 dict(id='BR5', file=BR, old='''Some(HubState::MovingOut | HubState::MovedOut | HubState::Deleted)''', new='''Some(HubState::MovingOut | HubState::Deleted)''', why='「已移出」的本機缺席被算成消失'),
 dict(id='BR6', file=BR, old='''Some(HubState::MovingOut | HubState::MovedOut | HubState::Deleted)''', new='''Some(HubState::MovedOut | HubState::Deleted)''', why='「移出中」的本機缺席被算成消失'),
 dict(id='BR7', file=BR, old='''None => vanished += 1,''', new='''None => {}''', why='不數消失的檔案'),
 dict(id='BR8', file=BR, old='''present += 1;''', new='''present += 0;''', why='不數還在的檔案（「全部都變」永遠不跳）'),
 dict(id='BR9', file=BR, old='''                let mine = match side {
                    Side::Local => &base.local,
                    Side::Remote => &base.remote,
                };''', new='''                let mine = match side {
                    Side::Local => &base.remote,
                    Side::Remote => &base.local,
                };''', why='拿另一側的基準比對'),
 dict(id='BR10', file=BR, old='''if changed(mine, now) {''', new='''if !changed(mine, now) {''', why='「變了」判反'),
 dict(id='BR11', file=BR, old='''if prior >= limits.min_files''', new='''if prior > limits.min_files''', why='大量消失的最少檔案數邊界差一'),
 dict(id='BR12', file=BR, old='''(vanished as u128) * 100 > (limits.max_vanished_pct as u128) * (prior as u128)''', new='''(vanished as u128) * 100 >= (limits.max_vanished_pct as u128) * (prior as u128)''', why='剛好等於門檻也跳（應為嚴格大於）'),
 dict(id='BR13', file=BR, old='''(vanished as u128) * 100 >''', new='''(vanished as u128) * 10 >''', why='百分比換算少乘十倍'),
 dict(id='BR14', file=BR, old='''        && present > 0
''', new='', why='沒有任何檔案還在時也算「全部都變」'),
 dict(id='BR15', file=BR, old='''&& present >= limits.min_files''', new='''&& present > limits.min_files''', why='「全部都變」的最少檔案數邊界差一'),
 dict(id='BR16', file=BR, old='''&& changed_n == present''', new='''&& changed_n > 0''', why='只要有一個變了就當「全部都變」'),
 dict(id='BR17', file=BR, old='''let mut v = check_side(Side::Local, kind, hub, baselines, local, limits);''', new='''let mut v = check_side(Side::Local, kind, hub, baselines, remote, limits);''', why='本機側檢查拿了雲端的掃描結果'),
 dict(id='BR18', file=BR, old='''if limits.trip_if_all_changed''', new='''if !limits.trip_if_all_changed''', why='「全部都變」開關判反'),
 dict(id='BR19', file=BR, old='''(limits.max_vanished_pct as u128) * (prior as u128)''', new='''(limits.max_vanished_pct as u128) * (present as u128)''', why='消失比例的分母用了還在的數量'),
 # ---------------- confirm ----------------
 dict(id='CF1', file=CF, old='''Some(d) => d < secs,''', new='''Some(d) => d <= secs,''', why='寬限期邊界差一（剛好到期還算在裡面）'),
 dict(id='CF2', file=CF, old='''None => true,''', new='''None => false,''', why='時間差溢位時當成「已過寬限期」（不安全方向）'),
 dict(id='CF3', file=CF, old='''Some(d) => d >= secs,''', new='''Some(d) => d > secs,''', why='最短間隔邊界差一（剛好隔夠還不算）'),
 dict(id='CF4', file=CF, old='''        Some(d) => d >= secs,
        None => false,''', new='''        Some(d) => d >= secs,
        None => true,''', why='時間差溢位時當成「已隔夠久」（不安全方向）'),
 dict(id='CF5', file=CF, old='''        self.absent.retain(|p, _| baselines.contains_key(p));
''', new='', why='基準沒有的路徑，消失紀錄不清（帳本只增不減）'),
 dict(id='CF6', file=CF, old='''        self.wrote
            .retain(|_, &mut t| within(t, now, policy.write_grace_secs));
''', new='', why='寫入紀錄永不過期（寬限期變成永久免死金牌）'),
 dict(id='CF7', file=CF, old='''if remote.is_seen(p) || self.wrote.contains_key(p) {''', new='''if remote.get(p).is_some() || self.wrote.contains_key(p) {''', why='同名多份被當成「沒看見」'),
 dict(id='CF8', file=CF, old='''if remote.is_seen(p) || self.wrote.contains_key(p) {''', new='''if remote.is_seen(p) {''', why='寬限期內的「沒看見」照樣計次'),
 dict(id='CF9', file=CF, old='''                self.absent.remove(p);
                continue;''', new='''                continue;''', why='看見了卻不重置連續沒看見的紀錄'),
 dict(id='CF10', file=CF, old='''e.rounds = e.rounds.saturating_add(1);''', new='''e.rounds = e.rounds.saturating_add(2);''', why='一次掃描算兩次'),
 dict(id='CF11', file=CF, old='''since: now,''', new='''since: 0,''', why='第一次沒看見的時間記成 0（最短間隔形同虛設）'),
 dict(id='CF12', file=CF, old='''        self.absent.remove(path);
''', new='', why='剛寫入時不清掉先前的消失紀錄'),
 dict(id='CF13', file=CF, old='''        if at > *e {
            *e = at;
        }''', new='''        *e = at;''', why='較早的寫入時間蓋掉較晚的'),
 dict(id='CF14', file=CF, old='''        if let Some(&t) = self.wrote.get(path) {
            if within(t, now, policy.write_grace_secs) {
                return false;
            }
        }
''', new='', why='（還原帳本不一致時）confirmed 自己不看寬限期'),
 dict(id='CF15', file=CF, old='''Some(a) => a.rounds >= policy.rounds && at_least(a.since, now, policy.min_gap_secs),''', new='''Some(a) => a.rounds > policy.rounds && at_least(a.since, now, policy.min_gap_secs),''', why='需要的次數多一次'),
 dict(id='CF16', file=CF, old='''Some(a) => a.rounds >= policy.rounds && at_least(a.since, now, policy.min_gap_secs),''', new='''Some(a) => a.rounds >= policy.rounds || at_least(a.since, now, policy.min_gap_secs),''', why='次數與間隔改成只要滿足其一'),
 dict(id='CF17', file=CF, old='''Some(a) => a.rounds >= policy.rounds && at_least(a.since, now, policy.min_gap_secs),''', new='''Some(a) => a.rounds >= policy.rounds,''', why='不看最短間隔'),
 dict(id='CF18', file=CF, old='''Some(a) => a.rounds >= policy.rounds && at_least(a.since, now, policy.min_gap_secs),''', new='''Some(a) => at_least(a.since, now, policy.min_gap_secs),''', why='不看連續次數'),
 # ---------------- guard ----------------
 dict(id='G1', file=G, old='''        self.held.clear();
''', new='', why='失敗／跳保險絲的那一輪還顯示上一輪擋下的項目'),
 dict(id='G2', file=G, old='''        self.ledger.observe(baselines, r, now, &self.cfg.confirm);
''', new='', why='完整掃描不記帳（永遠確認不了）'),
 dict(id='G3', file=G, old='''let approved = std::mem::take(&mut self.approved);''', new='''let approved = self.approved;''', why='使用者的批准用不完（之後每一輪都免檢查）'),
 dict(id='G4', file=G, old='''if let (Some(limits), false) = (&self.cfg.breaker, approved) {''', new='''if let (Some(limits), _) = (&self.cfg.breaker, approved) {''', why='批准無效（保險絲永遠擋）'),
 dict(id='G5', file=G, old='''            if !trips.is_empty() {
                return RoundPlan::Halted(trips);
            }
''', new='', why='保險絲跳了卻照常規劃'),
 dict(id='G6', file=G, old='''        matches!(
            it.decision.action,
            Action::RecycleLocal | Action::DropBaseline
        ) && it.seen_remote.is_none()''', new='''        matches!(it.decision.action, Action::RecycleLocal) && it.seen_remote.is_none()''', why='「清基準」不等確認'),
 dict(id='G7', file=G, old='''        matches!(
            it.decision.action,
            Action::RecycleLocal | Action::DropBaseline
        ) && it.seen_remote.is_none()''', new='''        matches!(it.decision.action, Action::DropBaseline) && it.seen_remote.is_none()''', why='「本機進回收」不等確認'),
 dict(id='G8', file=G, old='''        ) && it.seen_remote.is_none()
''', new='''        )
''', why='（冗餘）判斷函式不看規劃當下雲端有沒有看見'),
 dict(id='G9', file=G, old='''            && baselines.contains_key(&it.path)
''', new='', why='（冗餘）判斷函式不看基準裡有沒有這個路徑'),
 dict(id='G10', file=G, old='''&& !self.ledger.confirmed(&it.path, now, &self.cfg.confirm)''', new='''&& self.ledger.confirmed(&it.path, now, &self.cfg.confirm)''', why='確認了反而擋、沒確認反而放'),
 dict(id='G11', file=G, old='''breaker: Some(BreakerLimits::DEFAULT),''', new='''breaker: None,''', why='標準設定沒有保險絲'),
 dict(id='G12', file=G, old='''confirm: ConfirmPolicy::DEFAULT,''', new='''confirm: ConfirmPolicy::IMMEDIATE,''', why='標準設定沒有二次確認'),
 dict(id='G13', file=G, old='''plan: PlanConfig { local_root_len },''', new='''plan: PlanConfig { local_root_len: 0 },''', why='標準設定忽略根目錄長度'),
 dict(id='G14', file=G, old='''        self.ledger.wrote(path, at);''', new='''        let _ = (path, at);''', why='執行方回報的寫入不進帳本（寬限期失效）'),
 dict(id='G15', file=G, old='''plan_snapshots(kind, hub, baselines, l, r, self.cfg.plan);''', new='''plan_snapshots(kind, hub, baselines, l, r, PlanConfig::default());''', why='規劃時忽略設定的根目錄長度'),
 dict(id='G16', file=G, old='''        self.held = held;
''', new='', why='擋下的項目不回報'),
 # ---------------- round（規劃）----------------
 dict(id='RP1', file=Q, old='''        .chain(l.ambiguous.iter())
''', new='', why='本機同名多份的路徑不參與碰撞分組也不被規劃'),
 dict(id='RP2', file=Q, old='''        .chain(r.ambiguous.iter())
''', new='', why='雲端同名多份的路徑不參與碰撞分組也不被規劃'),
 dict(id='RP3', file=Q, old='''l.is_ambiguous(p) || r.is_ambiguous(p) || clash.contains(p)''', new='''r.is_ambiguous(p) || clash.contains(p)''', why='本機同名多份不擋'),
 dict(id='RP4', file=Q, old='''l.is_ambiguous(p) || r.is_ambiguous(p) || clash.contains(p)''', new='''l.is_ambiguous(p) || clash.contains(p)''', why='雲端同名多份不擋（會被讀成不存在）'),
 dict(id='RP5', file=Q, old='''l.is_ambiguous(p) || r.is_ambiguous(p) || clash.contains(p)''', new='''l.is_ambiguous(p) || r.is_ambiguous(p)''', why='大小寫／檔案資料夾碰撞不擋'),
 dict(id='RP6', file=Q, old='''Err(bad) if d.action.writes_local() => blocked(Problem::BadLocalName(bad)),''', new='''Err(bad) => blocked(Problem::BadLocalName(bad)),''', why='不寫本機的動作也因檔名被擋（本機已有的怪名字檔案連回收都做不了）'),
 dict(id='RP7', file=Q, old='''names::check_local_name(p, cfg.local_root_len)''', new='''names::check_local_name(p, 0)''', why='規劃時忽略根目錄長度'),
 dict(id='RP8', file=Q, old='''Action::RecycleLocal | Action::RecycleRemote => 2,''', new='''Action::RecycleLocal | Action::RecycleRemote => 1,''', why='回收和只動基準同級（先回收後補基準）'),
 dict(id='RP9', file=Q, old='''self.entries.len() + self.ambiguous.len()''', new='''self.entries.len()''', why='len 不算模糊路徑'),
 dict(id='RP10', file=Q, old='''self.entries.contains_key(path) || self.ambiguous.contains(path)''', new='''self.entries.contains_key(path)''', why='is_seen 不算模糊路徑'),
 dict(id='RP11', file=Q, old='''ScanOutcome::Complete(Snapshot { entries, ambiguous })''', new='''ScanOutcome::Complete(Snapshot {
            entries,
            ambiguous: BTreeSet::new(),
        })''', why='from_listing 丟掉模糊路徑'),
 dict(id='RP12', file=Q, old='''Abort::LocalScanFailed(e.clone())''', new='''Abort::RemoteScanFailed(e.clone())''', why='本機掃描失敗報成雲端失敗'),
 dict(id='RP13', file=Q, old='''    paths.extend(present.iter().copied());
''', new='', why='只看基準裡有的路徑（新檔永遠不被規劃）'),
 dict(id='S1', file=S, old='''        if self.ambiguous.contains(&path) {
            return;
        }
''', new='', why='第三份同名的檔案又被當成明確的一份'),
 dict(id='S2', file=S, old='''if self.entries.remove(&path).is_some() {''', new='''if self.entries.contains_key(&path) {''', why='第二份同名時留下第一份的指紋'),
 dict(id='S3', file=S, old='''        self.entries.remove(&path);
''', new='', why='mark_ambiguous 沒清掉原有的指紋（同時是明確又是模糊）'),
 # ---------------- decision：writes_local ----------------
 dict(id='D20', file=D, old='''            Action::DownloadRemoteRecycleLocalOld
                | Action::RedownloadRemoteOverDelete
                | Action::DownloadNew''', new='''            Action::RedownloadRemoteOverDelete
                | Action::DownloadNew''', why='下載覆蓋本機的動作不算寫本機（壞檔名不擋）'),
 dict(id='D21', file=D, old='''            Action::DownloadRemoteRecycleLocalOld
                | Action::RedownloadRemoteOverDelete
                | Action::DownloadNew''', new='''            Action::DownloadRemoteRecycleLocalOld
                | Action::DownloadNew''', why='雲端改的蓋過本機刪除的動作不算寫本機'),
 dict(id='D22', file=D, old='''            Action::DownloadRemoteRecycleLocalOld
                | Action::RedownloadRemoteOverDelete
                | Action::DownloadNew''', new='''            Action::DownloadRemoteRecycleLocalOld
                | Action::RedownloadRemoteOverDelete''', why='下載新檔不算寫本機'),
]

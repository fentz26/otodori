//! Interface languages. Strings are looked up by their English text.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En,
    Ko,
    ZhHans,
    ZhHant,
    Ja,
}

impl Lang {
    pub const ALL: [Lang; 5] = [Lang::En, Lang::Ko, Lang::ZhHans, Lang::ZhHant, Lang::Ja];

    /// The language's name in that language.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Ko => "한국어",
            Lang::ZhHans => "简体中文",
            Lang::ZhHant => "繁體中文",
            Lang::Ja => "日本語",
        }
    }

    /// Best match for the operating system's language.
    pub fn system() -> Lang {
        let loc = sys_locale::get_locale().unwrap_or_default().to_ascii_lowercase();
        if loc.starts_with("ko") {
            Lang::Ko
        } else if loc.starts_with("ja") {
            Lang::Ja
        } else if loc.starts_with("zh") {
            let hant = ["hant", "-tw", "-hk", "-mo", "_tw", "_hk", "_mo"].iter().any(|t| loc.contains(t));
            if hant { Lang::ZhHant } else { Lang::ZhHans }
        } else {
            Lang::En
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

pub fn current() -> Lang {
    Lang::ALL[CURRENT.load(Ordering::Relaxed) as usize % Lang::ALL.len()]
}

/// Translates an English interface string; unknown strings stay English.
pub fn tr(en: &'static str) -> &'static str {
    let idx = match current() {
        Lang::En => return en,
        Lang::Ko => 0,
        Lang::ZhHans => 1,
        Lang::ZhHant => 2,
        Lang::Ja => 3,
    };
    table().get(en).map_or(en, |t| t[idx])
}

/// tr() with {name} placeholders filled in.
pub fn trf(en: &'static str, args: &[(&str, &str)]) -> String {
    let mut s = tr(en).to_string();
    for (k, v) in args {
        s = s.replace(&format!("{{{k}}}"), v);
    }
    s
}

fn table() -> &'static HashMap<&'static str, [&'static str; 4]> {
    static T: OnceLock<HashMap<&'static str, [&'static str; 4]>> = OnceLock::new();
    T.get_or_init(|| STRINGS.iter().map(|(en, t)| (*en, *t)).collect())
}

/// English → [Korean, Simplified Chinese, Traditional Chinese, Japanese].
const STRINGS: &[(&str, [&str; 4])] = &[
    ("No audio output found", ["오디오 출력 장치를 찾을 수 없습니다", "未找到音频输出设备", "找不到音訊輸出裝置", "オーディオ出力が見つかりません"]),
    ("Couldn't play this file", ["이 파일을 재생할 수 없습니다", "无法播放此文件", "無法播放此檔案", "このファイルを再生できません"]),
    ("Now Playing colours", ["재생 중 화면 색상", "正在播放界面颜色", "正在播放畫面顏色", "再生中画面の色"]),
    ("Take the background from the cover, or keep the app's colours", ["커버에서 배경색을 가져오거나 앱 색상을 유지합니다", "从封面取背景色，或保持应用颜色", "從封面取背景色，或保持應用程式顏色", "カバーから背景色を取るか、アプリの色のままにします"]),
    ("From cover", ["커버", "来自封面", "來自封面", "カバーから"]),
    ("Row stripes", ["행 줄무늬", "行条纹", "列條紋", "行のストライプ"]),
    ("Shade every other row in the track list, or keep all rows the same", ["트랙 목록에서 한 줄씩 음영을 넣거나 모든 행을 같게 유지합니다", "在曲目列表中隔行加深，或让所有行保持一致", "在曲目列表中隔列加深，或讓所有列保持一致", "トラックリストの行を1行おきに色分けするか、すべて同じにします"]),
    ("Striped", ["줄무늬", "条纹", "條紋", "ストライプ"]),
    ("Plain", ["기본", "普通", "一般", "標準"]),
    ("App", ["앱", "应用", "應用程式", "アプリ"]),
    ("Chill mode", ["칠 모드", "休闲模式", "休閒模式", "チルモード"]),
    ("When you leave it playing, only the lyrics stay on screen", ["재생 중 자리를 비우면 가사만 화면에 남습니다", "离开时只在屏幕上保留歌词", "離開時只在螢幕上保留歌詞", "そのまま再生していると歌詞だけが画面に残ります"]),
    ("Off", ["끄기", "关闭", "關閉", "オフ"]),
    ("After {n} s", ["{n}초 후", "{n} 秒后", "{n} 秒後", "{n} 秒後"]),
    ("Look up titles, albums and years for a song from the ⋯ menu in its details", ["세부 정보의 ⋯ 메뉴에서 곡의 제목, 앨범, 연도를 찾습니다", "在详情的 ⋯ 菜单中查找歌曲的标题、专辑和年份", "在詳細資訊的 ⋯ 選單中查詢歌曲的標題、專輯和年份", "詳細の ⋯ メニューから曲のタイトル・アルバム・年を調べます"]),
    ("Access token", ["액세스 토큰", "访问令牌", "存取權杖", "アクセストークン"]),
    ("Optional. Kept on this computer only", ["선택 사항. 이 컴퓨터에만 저장됩니다", "可选，仅保存在此电脑上", "選填，僅儲存在此電腦上", "任意。このコンピュータにのみ保存されます"]),
    ("{n} songs selected", ["{n}곡 선택됨", "已选择 {n} 首歌曲", "已選取 {n} 首歌曲", "{n} 曲を選択中"]),
    ("No song selected", ["선택한 곡 없음", "未选择歌曲", "未選取歌曲", "曲が選択されていません"]),
    ("Searching…", ["검색 중…", "正在搜索…", "正在搜尋…", "検索中…"]),
    ("No matches", ["일치하는 항목 없음", "没有匹配项", "沒有符合項目", "一致なし"]),
    ("Fill the form with this match", ["이 결과로 양식 채우기", "用此结果填写表单", "用此結果填寫表單", "この結果でフォームを埋める"]),
    ("Fetching cover…", ["커버를 가져오는 중…", "正在获取封面…", "正在取得封面…", "カバーを取得中…"]),
    ("Now playing", ["재생 중", "正在播放", "正在播放", "再生中"]),
    ("Look up on MusicBrainz…", ["MusicBrainz에서 찾기…", "在 MusicBrainz 上查找…", "在 MusicBrainz 上查詢…", "MusicBrainz で調べる…"]),
    ("Spatial", ["공간 음향", "空间音频", "空間音訊", "空間オーディオ"]),
    ("Open in full view", ["전체 화면으로 열기", "全屏打开", "全螢幕開啟", "全画面で開く"]),
    ("Play", ["재생", "播放", "播放", "再生"]),
    ("Play next", ["다음에 재생", "下一首播放", "下一首播放", "次に再生"]),
    ("Add to queue", ["대기열에 추가", "添加到队列", "加入佇列", "キューに追加"]),
    ("Shuffle this list", ["이 목록 셔플", "随机播放此列表", "隨機播放此清單", "このリストをシャッフル"]),
    ("Show {name}", ["{name} 보기", "显示 {name}", "顯示 {name}", "{name} を表示"]),
    ("Every track from your folders and playlists", ["폴더와 플레이리스트의 모든 트랙", "来自文件夹和播放列表的所有曲目", "來自資料夾和播放清單的所有曲目", "フォルダとプレイリストのすべての曲"]),
    ("Group versions of a song", ["곡의 여러 버전 묶기", "合并同一首歌的不同版本", "合併同一首歌的不同版本", "同じ曲のバージョンをまとめる"]),
    ("Atmos, lossless and MP3 files of one song show as one row; every version is in the details", ["한 곡의 Atmos, 무손실, MP3 파일이 한 줄로 표시되며 모든 버전은 세부 정보에 있습니다", "同一首歌的 Atmos、无损和 MP3 文件显示为一行，所有版本在详情中", "同一首歌的 Atmos、無損和 MP3 檔案顯示為一列，所有版本在詳細資訊中", "1曲の Atmos・ロスレス・MP3 を1行で表示し、すべてのバージョンは詳細に表示"]),
    ("Look inside subfolders", ["하위 폴더 포함", "包含子文件夹", "包含子資料夾", "サブフォルダも読み込む"]),
    ("When you add a folder", ["폴더를 추가할 때", "添加文件夹时", "加入資料夾時", "フォルダを追加するとき"]),
    ("Skip videos without sound", ["소리 없는 동영상 건너뛰기", "跳过无声视频", "略過無聲影片", "音声のない動画をスキップ"]),
    ("Like Apple Music's animated artwork", ["Apple Music의 애니메이션 아트워크 등", "例如 Apple Music 的动态封面", "例如 Apple Music 的動態封面", "Apple Music のアニメーションアートワークなど"]),
    ("Skip music videos", ["뮤직비디오 건너뛰기", "跳过音乐视频", "略過音樂影片", "ミュージックビデオをスキップ"]),
    ("Video files that also have sound", ["소리가 있는 동영상 파일", "带声音的视频文件", "帶聲音的影片檔案", "音声付きの動画ファイル"]),
    ("Versions", ["버전", "版本", "版本", "バージョン"]),
    ("{n} versions of this song", ["이 곡의 버전 {n}개", "此歌曲的 {n} 个版本", "此歌曲的 {n} 個版本", "この曲の {n} バージョン"]),
    ("Sidebar", ["사이드바", "侧边栏", "側邊欄", "サイドバー"]),
    ("Keep it open, or slide it in when the pointer reaches the window's left edge", ["항상 열어 두거나, 포인터가 창 왼쪽 가장자리에 닿으면 밀어서 표시", "保持打开，或在指针移到窗口左边缘时滑出", "保持開啟，或在指標移到視窗左邊緣時滑出", "常に表示するか、ポインタがウインドウの左端に来たときにスライド表示"]),
    ("Always shown", ["항상 표시", "始终显示", "永遠顯示", "常に表示"]),
    ("Show on hover", ["가리키면 표시", "悬停时显示", "懸停時顯示", "ホバーで表示"]),
    ("Music folders you added", ["추가한 음악 폴더", "你添加的音乐文件夹", "你加入的音樂資料夾", "追加した音楽フォルダ"]),
    ("Lists you put tracks in", ["트랙을 넣은 목록", "你放入曲目的列表", "你放入曲目的清單", "曲を入れたリスト"]),
    ("Lists that follow saved filters", ["저장된 필터를 따르는 목록", "按保存的筛选生成的列表", "依儲存的篩選產生的清單", "保存したフィルターに従うリスト"]),
    ("Track counts", ["트랙 수", "曲目数", "曲目數", "曲数"]),
    ("The number beside each list", ["각 목록 옆의 숫자", "每个列表旁的数字", "每個清單旁的數字", "各リストの横の数"]),
    ("Keep the sidebar open", ["사이드바 계속 열기", "保持侧边栏打开", "保持側邊欄開啟", "サイドバーを開いたままにする"]),
    ("Hide the sidebar", ["사이드바 숨기기", "隐藏侧边栏", "隱藏側邊欄", "サイドバーを隠す"]),
    ("New playlist", ["새 플레이리스트", "新建播放列表", "新增播放清單", "新規プレイリスト"]),
    ("All tracks", ["모든 트랙", "全部曲目", "所有曲目", "すべての曲"]),
    ("Added files", ["추가한 파일", "添加的文件", "加入的檔案", "追加したファイル"]),
    ("Colour", ["색상", "颜色", "顏色", "カラー"]),
    ("Export as playlist file…", ["플레이리스트 파일로 내보내기…", "导出为播放列表文件…", "匯出為播放清單檔案…", "プレイリストファイルとして書き出す…"]),
    ("Rescan", ["다시 스캔", "重新扫描", "重新掃描", "再スキャン"]),
    ("Remove folder from Otodori", ["Otodori에서 폴더 제거", "从 Otodori 移除文件夹", "從 Otodori 移除資料夾", "Otodori からフォルダを削除"]),
    ("Delete smart list", ["스마트 목록 삭제", "删除智能列表", "刪除智慧清單", "スマートリストを削除"]),
    ("Delete playlist", ["플레이리스트 삭제", "删除播放列表", "刪除播放清單", "プレイリストを削除"]),
    ("Added to playlist", ["플레이리스트에 추가됨", "已添加到播放列表", "已加入播放清單", "プレイリストに追加しました"]),
    ("New smart list", ["새 스마트 목록", "新建智能列表", "新增智慧清單", "新規スマートリスト"]),
    ("Add a folder", ["폴더 추가", "添加文件夹", "加入資料夾", "フォルダを追加"]),
    ("Playlist exported", ["플레이리스트를 내보냈습니다", "播放列表已导出", "播放清單已匯出", "プレイリストを書き出しました"]),
    ("Couldn't save the playlist file", ["플레이리스트 파일을 저장하지 못했습니다", "无法保存播放列表文件", "無法儲存播放清單檔案", "プレイリストファイルを保存できませんでした"]),
    ("Edit info", ["정보 편집", "编辑信息", "編輯資訊", "情報を編集"]),
    ("This file's format can't be edited", ["이 파일 형식은 편집할 수 없습니다", "无法编辑此文件格式", "無法編輯此檔案格式", "このファイル形式は編集できません"]),
    ("Choose a cover", ["커버 선택", "选择封面", "選擇封面", "カバーを選択"]),
    ("Image", ["이미지", "图片", "圖片", "画像"]),
    ("Saved to the file", ["파일에 저장했습니다", "已保存到文件", "已儲存到檔案", "ファイルに保存しました"]),
    ("Saved into the file, so DJ apps see it too", ["파일에 저장되므로 DJ 앱에서도 보입니다", "保存到文件中，DJ 软件也能看到", "儲存到檔案中，DJ 軟體也能看到", "ファイルに保存されるので DJ アプリにも反映されます"]),
    ("Album artist", ["앨범 아티스트", "专辑艺人", "專輯藝人", "アルバムアーティスト"]),
    ("Detected", ["감지값", "检测值", "偵測值", "検出値"]),
    ("Comment", ["코멘트", "注释", "註解", "コメント"]),
    ("Cover", ["커버", "封面", "封面", "カバー"]),
    ("Will be removed", ["제거 예정", "将被移除", "將被移除", "削除されます"]),
    ("Choose…", ["선택…", "选择…", "選擇…", "選択…"]),
    ("Saving…", ["저장 중…", "正在保存…", "正在儲存…", "保存中…"]),
    ("Add to playlist", ["플레이리스트에 추가", "添加到播放列表", "加入播放清單", "プレイリストに追加"]),
    ("Move to playlist", ["플레이리스트로 이동", "移到播放列表", "移到播放清單", "プレイリストへ移動"]),
    ("Remove from playlist", ["플레이리스트에서 제거", "从播放列表移除", "從播放清單移除", "プレイリストから削除"]),
    ("Hide until the folder is rescanned", ["폴더를 다시 스캔할 때까지 숨기기", "隐藏，直到重新扫描文件夹", "隱藏，直到重新掃描資料夾", "フォルダを再スキャンするまで隠す"]),
    ("Remove from Otodori", ["Otodori에서 제거", "从 Otodori 移除", "從 Otodori 移除", "Otodori から削除"]),
    ("Folders", ["폴더", "文件夹", "資料夾", "フォルダ"]),
    ("Playlists", ["플레이리스트", "播放列表", "播放清單", "プレイリスト"]),
    ("Smart lists", ["스마트 목록", "智能列表", "智慧清單", "スマートリスト"]),
    ("Drop a folder here", ["여기에 폴더를 놓으세요", "将文件夹拖到这里", "將資料夾拖到這裡", "ここにフォルダをドロップ"]),
    ("Drag tracks here", ["여기로 트랙을 끌어오세요", "将曲目拖到这里", "將曲目拖到這裡", "ここに曲をドラッグ"]),
    ("Saved filters", ["저장된 필터", "保存的筛选", "儲存的篩選", "保存したフィルター"]),
    ("New smart list from the current filters", ["현재 필터로 새 스마트 목록", "用当前筛选新建智能列表", "用目前篩選新增智慧清單", "現在のフィルターで新規スマートリスト"]),
    ("Send report", ["보고서 보내기", "发送报告", "傳送報告", "レポートを送信"]),
    ("Sends the crash log and system details. No file names.", ["충돌 로그와 시스템 정보를 보냅니다. 파일 이름은 포함되지 않습니다.", "发送崩溃日志和系统信息，不含文件名。", "傳送當機記錄與系統資訊，不含檔名。", "クラッシュログとシステム情報を送信します。ファイル名は含まれません。"]),
    ("Report sent — thank you", ["보고서를 보냈습니다 — 감사합니다", "报告已发送 — 谢谢", "回報已送出 — 謝謝", "レポートを送信しました — ありがとうございます"]),
    ("Couldn't send the report", ["보고서를 보내지 못했습니다", "无法发送报告", "無法傳送回報", "レポートを送信できませんでした"]),
    ("What happened? (optional)", ["무슨 일이 있었나요? (선택)", "发生了什么？（可选）", "發生了什麼？（選填）", "何が起きましたか？（任意）"]),
    ("System details are sent with it, without file names. Reports are public, so leave out personal details.", ["시스템 정보가 함께 전송되며 파일 이름은 포함되지 않습니다. 신고는 공개되므로 개인 정보는 적지 마세요.", "会一并发送系统信息，不含文件名。报告是公开的，请勿填写个人信息。", "會一併傳送系統資訊，不含檔名。回報是公開的，請勿填寫個人資訊。", "システム情報も送信されます（ファイル名は含みません）。報告は公開されるため、個人情報は書かないでください。"]),
    ("Motion artwork", ["모션 아트워크", "动态封面", "動態封面", "モーションアートワーク"]),
    ("Play animated covers from Apple Music downloads. Needs ffmpeg.", ["Apple Music 다운로드의 움직이는 커버를 재생합니다. ffmpeg가 필요합니다.", "播放 Apple Music 下载中的动态封面，需要 ffmpeg。", "播放 Apple Music 下載中的動態封面，需要 ffmpeg。", "Apple Music のダウンロードにある動くカバーを再生します。ffmpeg が必要です。"]),
    ("Display", ["표시", "显示", "顯示", "表示"]),
    ("Search tags", ["태그 검색", "搜索标签", "搜尋標籤", "タグを検索"]),
    ("No matching tags", ["일치하는 태그 없음", "没有匹配的标签", "沒有符合的標籤", "一致するタグはありません"]),
    ("Official release", ["공식 릴리스", "正式版", "正式版", "公式リリース"]),
    ("Community release", ["커뮤니티 릴리스", "社区版", "社群版", "コミュニティ版"]),
    ("{v} is available — pull and rebuild", ["{v} 사용 가능 — pull 후 다시 빌드하세요", "{v} 已推出 — 请 pull 后重新构建", "{v} 已推出 — 請 pull 後重新建置", "{v} が利用可能です — pull して再ビルドしてください"]),
    ("Reports are posted publicly so fixes can be tracked. Please don't include personal details.", ["신고 내용은 수정 사항을 추적할 수 있도록 공개됩니다. 개인 정보는 적지 마세요.", "报告会公开发布以便跟踪修复，请勿填写个人信息。", "回報會公開發布以便追蹤修正，請勿填寫個人資訊。", "修正を追跡できるよう報告は公開されます。個人情報は書かないでください。"]),
    ("Thank you — your report was sent.", ["감사합니다 — 신고가 전송되었습니다.", "谢谢 — 报告已发送。", "謝謝 — 回報已送出。", "ありがとうございます — 報告を送信しました。"]),
    ("Close", ["닫기", "关闭", "關閉", "閉じる"]),
    ("What happened? What were you doing?", ["무슨 일이 있었나요? 무엇을 하고 있었나요?", "发生了什么？你当时在做什么？", "發生了什麼？你當時在做什麼？", "何が起きましたか？何をしていましたか？"]),
    ("Include the crash report from last time", ["지난번 충돌 보고서 포함", "附上上次的崩溃报告", "附上上次的當機報告", "前回のクラッシュレポートを含める"]),
    ("What's sent", ["전송되는 내용", "发送的内容", "傳送的內容", "送信される内容"]),
    ("Couldn't send: {e}", ["전송 실패: {e}", "无法发送：{e}", "無法傳送：{e}", "送信できませんでした: {e}"]),
    ("You've sent a few reports already — please wait a little before sending another.", ["이미 여러 번 신고했습니다 — 잠시 후 다시 보내 주세요.", "你已经发送了几份报告，请稍后再发送。", "你已送出幾份回報，請稍後再傳送。", "すでに何件か送信されています。少し時間をおいてからお送りください。"]),
    ("Sending…", ["전송 중…", "正在发送…", "正在傳送…", "送信中…"]),
    ("Send", ["보내기", "发送", "傳送", "送信"]),
    ("Report on GitHub instead", ["대신 GitHub에서 신고", "改为在 GitHub 上报告", "改在 GitHub 上回報", "代わりに GitHub で報告"]),
    ("Same key", ["같은 키", "同调", "同調", "同じキー"]),
    ("+1 energy", ["+1 에너지", "能量 +1", "能量 +1", "エネルギー +1"]),
    ("−1 energy", ["−1 에너지", "能量 −1", "能量 −1", "エネルギー −1"]),
    ("Relative", ["관계조", "关系调", "關係調", "平行調"]),
    ("Key clash", ["키 충돌", "调性冲突", "調性衝突", "キーが合わない"]),
    ("Plays in", ["재생 키", "实际调性", "實際調性", "再生キー"]),
    ("Mixing from", ["믹스 기준 트랙", "混音起点", "混音起點", "ミックス元"]),
    ("Largest speed change to allow", ["허용할 최대 속도 변경", "允许的最大速度变化", "允許的最大速度變化", "許容する最大の速度変更"]),
    ("Harmonic only", ["하모닉만", "仅和谐调", "僅和諧調", "ハーモニックのみ"]),
    ("Any key", ["모든 키", "任意调性", "任意調性", "すべてのキー"]),
    ("Match", ["매치", "匹配", "匹配", "相性"]),
    ("Diagnostics", ["진단 정보", "诊断信息", "診斷資訊", "診断情報"]),
    ("Version and system details, without file names", ["파일 이름 없이 버전과 시스템 정보만", "版本与系统信息，不含文件名", "版本與系統資訊，不含檔名", "バージョンとシステム情報（ファイル名は含みません）"]),
    ("Copy", ["복사", "复制", "複製", "コピー"]),
    ("Report a problem", ["문제 신고", "报告问题", "回報問題", "問題を報告"]),
    ("Exact", ["정확히", "精确", "精確", "指定"]),
    ("Range", ["범위", "范围", "範圍", "範囲"]),
    ("Flat keys", ["플랫 키", "降号调", "降記號調", "フラット"]),
    ("Sharp keys", ["샤프 키", "升号调", "升記號調", "シャープ"]),
    ("Major", ["메이저", "大调", "大調", "メジャー"]),
    ("Minor", ["마이너", "小调", "小調", "マイナー"]),
    ("Include compatible keys", ["호환 키 포함", "包含兼容调", "包含相容調", "相性の良いキーも含める"]),
    ("Clear all filters", ["필터 모두 지우기", "清除所有筛选", "清除所有篩選", "すべてのフィルタを解除"]),
    ("File", ["파일", "文件", "檔案", "ファイル"]),
    ("Edit", ["편집", "编辑", "編輯", "編集"]),
    ("View", ["보기", "显示", "顯示", "表示"]),
    ("Window", ["윈도우", "窗口", "視窗", "ウインドウ"]),
    ("Help", ["도움말", "帮助", "說明", "ヘルプ"]),
    ("Hide", ["가리기", "隐藏", "隱藏", "隠す"]),
    ("Quit", ["종료", "退出", "結束", "終了"]),
    ("Open…", ["열기…", "打开…", "開啟…", "開く…"]),
    ("Next tab", ["다음 탭", "下一个标签页", "下一個分頁", "次のタブ"]),
    ("Previous tab", ["이전 탭", "上一个标签页", "上一個分頁", "前のタブ"]),
    ("Report a Problem…", ["문제 신고…", "报告问题…", "回報問題…", "問題を報告…"]),
    ("Audio", ["오디오", "音频", "音訊", "オーディオ"]),
    ("Otodori closed unexpectedly last time", ["지난번에 Otodori가 예기치 않게 종료되었습니다", "Otodori 上次意外退出", "Otodori 上次意外結束", "前回 Otodori が予期せず終了しました"]),
    ("Report", ["신고", "报告", "回報", "報告"]),
    ("Dismiss", ["닫기", "忽略", "略過", "閉じる"]),
    ("Copy diagnostics", ["진단 정보 복사", "复制诊断信息", "複製診斷資訊", "診断情報をコピー"]),
    ("About", ["정보", "关于", "關於", "情報"]),
    ("Built from source", ["소스에서 빌드됨", "从源码构建", "從原始碼建置", "ソースからビルド"]),
    ("Update with git pull and cargo build. Automatic updates are off for source builds.", ["git pull과 cargo build로 업데이트하세요. 소스 빌드는 자동 업데이트가 꺼져 있습니다.", "请用 git pull 和 cargo build 更新。源码构建不会自动更新。", "請用 git pull 與 cargo build 更新。原始碼建置不會自動更新。", "git pull と cargo build で更新してください。ソースビルドは自動更新されません。"]),
    ("Release build", ["릴리스 빌드", "正式版", "正式版", "リリース版"]),
    ("Send what went wrong, with anonymous system details", ["문제 내용을 익명 시스템 정보와 함께 보내기", "发送问题说明及匿名系统信息", "傳送問題說明與匿名系統資訊", "問題の内容を匿名のシステム情報とともに送信"]),
    ("Copied", ["복사됨", "已复制", "已複製", "コピーしました"]),
    ("Tempo is uncertain", ["템포가 불확실합니다", "速度不确定", "速度不確定", "テンポが不確かです"]),
    ("Could also be {k}", ["{k}일 수도 있습니다", "也可能是 {k}", "也可能是 {k}", "{k} の可能性もあります"]),
    ("also fits", ["다음도 가능", "也符合", "也符合", "次も該当"]),
    ("close to", ["가까운 키", "接近", "接近", "近い"]),
    ("Loudness", ["라우드니스", "响度", "響度", "ラウドネス"]),
    ("Spectrum", ["스펙트럼", "频谱", "頻譜", "スペクトラム"]),
    ("Stops at {f} kHz — may be from a lossy file", ["{f} kHz에서 끊김 — 손실 파일에서 변환되었을 수 있음", "止于 {f} kHz — 可能由有损文件转换", "止於 {f} kHz — 可能由有損檔案轉換", "{f} kHz で途切れています — 非可逆ファイルから変換された可能性"]),
    ("Up to {f} kHz", ["{f} kHz까지", "最高 {f} kHz", "最高 {f} kHz", "{f} kHz まで"]),
    ("Confident", ["확실", "可信", "可信", "確実"]),
    ("Fairly sure", ["대체로 확실", "比较确定", "比較確定", "ほぼ確実"]),
    ("Uncertain", ["불확실", "不确定", "不確定", "不確か"]),
    ("LUFS", ["LUFS", "LUFS", "LUFS", "LUFS"]),
    ("Peak", ["피크", "峰值", "峰值", "ピーク"]),
    ("General", ["일반", "通用", "一般", "一般"]),
    ("Analysis", ["분석", "分析", "分析", "分析"]),
    ("Interface language", ["인터페이스 언어", "界面语言", "介面語言", "表示言語"]),
    ("Open the tabs you had last time", ["마지막으로 열었던 탭 열기", "打开上次的标签页", "開啟上次的分頁", "前回のタブを開く"]),
    ("Follow the system, or always light or dark", ["시스템 설정을 따르거나 항상 라이트/다크", "跟随系统，或始终浅色/深色", "跟隨系統，或一律淺色/深色", "システムに合わせるか、常にライト/ダーク"]),
    ("Colour for active filters and highlights", ["활성 필터와 강조 표시 색상", "启用的筛选和高亮颜色", "啟用中篩選與醒目提示的顏色", "有効なフィルタとハイライトの色"]),
    ("Size of everything in the window", ["창 안의 모든 요소 크기", "窗口中所有内容的大小", "視窗中所有內容的大小", "ウインドウ内の表示サイズ"]),
    ("How keys are spelled", ["키 표기 방식", "调名的写法", "調名的寫法", "キーの表記方法"]),
    ("Notation for harmonic mixing", ["하모닉 믹싱 표기법", "和声混音的标记法", "和聲混音的標記法", "ハーモニックミックスの表記"]),
    ("Advanced analysis", ["고급 분석", "高级分析", "進階分析", "詳細分析"]),
    ("Loudness, true peak, lossless check and confidence. Runs after the basic result.", ["라우드니스, 트루 피크, 무손실 검사, 신뢰도. 기본 결과 후에 실행됩니다.", "响度、真峰值、无损检测和置信度。在基本结果之后运行。", "響度、真峰值、無損檢測與可信度。在基本結果之後執行。", "ラウドネス、トゥルーピーク、ロスレス検査、信頼度。基本結果の後に実行されます。"]),
    ("Tracks analysed at once. Takes effect after restart.", ["동시에 분석하는 트랙 수. 재시작 후 적용됩니다.", "同时分析的曲目数。重启后生效。", "同時分析的曲目數。重新啟動後生效。", "同時に分析するトラック数。再起動後に反映されます。"]),
    ("Kept by Otodori, never written into your files", ["Otodori가 보관하며 파일에 기록하지 않습니다", "由 Otodori 保存，绝不写入你的文件", "由 Otodori 保存，絕不寫入你的檔案", "Otodori が保存し、ファイルには書き込みません"]),
    ("Back to the default columns", ["기본 열로 되돌리기", "恢复默认列", "恢復預設欄位", "既定の列に戻す"]),
    ("Data folder", ["데이터 폴더", "数据文件夹", "資料夾", "データフォルダ"]),
    ("Where settings, cache and ratings are kept", ["설정, 캐시, 평점이 저장되는 위치", "设置、缓存和评分的存放位置", "設定、快取與評分的存放位置", "設定・キャッシュ・評価の保存場所"]),
    ("Open", ["열기", "打开", "開啟", "開く"]),
    ("Look for a new version when Otodori opens", ["Otodori를 열 때 새 버전 확인", "打开 Otodori 时检查新版本", "開啟 Otodori 時檢查新版本", "起動時に新しいバージョンを確認"]),
    ("Download in the background; it applies on the next launch", ["백그라운드에서 다운로드하고 다음 실행 시 적용", "在后台下载，下次启动时生效", "在背景下載，下次啟動時生效", "バックグラウンドでダウンロードし、次回起動時に適用"]),
    ("Accent", ["강조 색상", "强调色", "強調色", "アクセント"]),
    ("Details", ["상세 정보", "详细信息", "詳細資訊", "詳細"]),
    ("Select a track", ["트랙을 선택하세요", "选择一首曲目", "選擇一首曲目", "トラックを選択"]),
    ("Clear tab", ["탭 비우기", "清空标签页", "清空分頁", "タブを空にする"]),
    ("Song checker", ["곡 체커", "歌曲检查器", "歌曲檢查器", "ソングチェッカー"]),
    ("Loading settings", ["설정 불러오는 중", "正在载入设置", "正在載入設定", "設定を読み込み中"]),
    ("Loading analysis cache", ["분석 캐시 불러오는 중", "正在载入分析缓存", "正在載入分析快取", "分析キャッシュを読み込み中"]),
    ("Loading ratings & tags", ["평점 및 태그 불러오는 중", "正在载入评分与标签", "正在載入評分與標籤", "評価とタグを読み込み中"]),
    ("Restoring tabs", ["탭 복원 중", "正在恢复标签页", "正在還原分頁", "タブを復元中"]),
    ("Checking for updates", ["업데이트 확인 중", "正在检查更新", "正在檢查更新", "アップデートを確認中"]),
    ("Couldn't check for updates", ["업데이트를 확인할 수 없습니다", "无法检查更新", "無法檢查更新", "アップデートを確認できませんでした"]),
    ("Ready", ["준비 완료", "就绪", "就緒", "準備完了"]),
    ("Settings…", ["설정…", "设置…", "設定…", "設定…"]),
    ("About Otodori", ["Otodori 정보", "关于 Otodori", "關於 Otodori", "Otodori について"]),
    ("Click anywhere to close", ["아무 곳이나 클릭하여 닫기", "点击任意位置关闭", "點擊任意位置關閉", "クリックで閉じる"]),
    ("Scanning…", ["스캔 중…", "正在扫描…", "正在掃描…", "スキャン中…"]),
    ("Settings", ["설정", "设置", "設定", "設定"]),
    ("New tab", ["새 탭", "新建标签页", "新增分頁", "新規タブ"]),
    ("Rename", ["이름 변경", "重命名", "重新命名", "名前を変更"]),
    ("Color", ["색상", "颜色", "顏色", "カラー"]),
    ("Custom", ["사용자 지정", "自定义", "自訂", "カスタム"]),
    ("None", ["없음", "无", "無", "なし"]),
    ("Close tab", ["탭 닫기", "关闭标签页", "關閉分頁", "タブを閉じる"]),
    ("Close other tabs", ["다른 탭 닫기", "关闭其他标签页", "關閉其他分頁", "他のタブを閉じる"]),
    ("{n} tracks", ["{n}곡", "{n} 首", "{n} 首", "{n} 曲"]),
    ("{n} analyzing", ["{n}곡 분석 중", "{n} 首分析中", "{n} 首分析中", "{n} 曲を分析中"]),
    ("Drop music here", ["여기에 음악을 끌어다 놓으세요", "将音乐拖到这里", "將音樂拖曳到這裡", "ここに音楽をドロップ"]),
    ("Tracks or folders · MP3, AAC, ALAC, FLAC, WAV, DSD, Dolby Atmos", ["트랙 또는 폴더 · MP3, AAC, ALAC, FLAC, WAV, DSD, Dolby Atmos", "单曲或文件夹 · MP3、AAC、ALAC、FLAC、WAV、DSD、杜比全景声", "單曲或資料夾 · MP3、AAC、ALAC、FLAC、WAV、DSD、杜比全景聲", "トラックまたはフォルダ · MP3、AAC、ALAC、FLAC、WAV、DSD、Dolby Atmos"]),
    ("Add to “{tab}”", ["“{tab}”에 추가", "添加到“{tab}”", "加入「{tab}」", "「{tab}」に追加"]),
    ("Open “{name}”", ["“{name}” 열기", "打开“{name}”", "開啟「{name}」", "「{name}」を開く"]),
    ("Open {n} folders", ["폴더 {n}개 열기", "打开 {n} 个文件夹", "開啟 {n} 個資料夾", "{n} 個のフォルダを開く"]),
    ("Search", ["검색", "搜索", "搜尋", "検索"]),
    ("Any", ["전체", "不限", "不限", "指定なし"]),
    ("Starred", ["즐겨찾기", "星标", "星號", "スター付き"]),
    ("Any rating", ["모든 평점", "不限评分", "不限評分", "すべての評価"]),
    ("Tags", ["태그", "标签", "標籤", "タグ"]),
    ("No tags yet", ["아직 태그가 없습니다", "暂无标签", "尚無標籤", "タグはまだありません"]),
    ("Clear filter", ["필터 지우기", "清除筛选", "清除篩選", "フィルタを解除"]),
    ("Speed", ["속도", "速度", "速度", "速度"]),
    ("Preview tempo and key at a different playback speed", ["다른 재생 속도에서의 템포와 키 미리보기", "预览不同播放速度下的速度与调性", "預覽不同播放速度下的速度與調性", "再生速度を変えたときのテンポとキーをプレビュー"]),
    ("Key lock", ["키 고정", "锁定调性", "鎖定調性", "キーロック"]),
    ("Keep the original key when changing speed", ["속도를 바꿔도 원래 키 유지", "改变速度时保持原调", "改變速度時保持原調", "速度を変えても元のキーを保持"]),
    ("Reset", ["초기화", "重置", "重設", "リセット"]),
    ("Columns", ["열", "列", "欄位", "列"]),
    ("Clear list", ["목록 비우기", "清空列表", "清空列表", "リストを消去"]),
    ("Analyzing {n}…", ["{n}곡 분석 중…", "正在分析 {n} 首…", "正在分析 {n} 首…", "{n} 曲を分析中…"]),
    ("{shown} of {total} tracks · {size}", ["{total}곡 중 {shown}곡 · {size}", "{shown} / {total} 首 · {size}", "{shown} / {total} 首 · {size}", "{total} 曲中 {shown} 曲 · {size}"]),
    ("{total} tracks · {size}", ["{total}곡 · {size}", "{total} 首 · {size}", "{total} 首 · {size}", "{total} 曲 · {size}"]),
    ("Mixing with", ["믹스 기준", "混音参照", "混音參照", "ミックス相手"]),
    ("Tempo ±", ["템포 ±", "速度 ±", "速度 ±", "テンポ ±"]),
    ("Half/double time", ["하프/더블 타임", "半速/倍速", "半速/倍速", "ハーフ/ダブルタイム"]),
    ("Harmonic keys only", ["하모닉 키만", "仅限和谐调", "僅限和諧調", "ハーモニックキーのみ"]),
    ("Open as tab", ["탭으로 열기", "在标签页中打开", "在分頁中開啟", "タブで開く"]),
    ("Done", ["완료", "完成", "完成", "完了"]),
    ("Key", ["키", "调性", "調性", "キー"]),
    ("Tempo Δ", ["템포 Δ", "速度差", "速度差", "テンポ差"]),
    ("Key after", ["변경 후 키", "变速后调性", "變速後調性", "変更後のキー"]),
    ("Length", ["길이", "时长", "時長", "長さ"]),
    ("Rating", ["평점", "评分", "評分", "評価"]),
    ("Quality", ["음질", "音质", "音質", "音質"]),
    ("Format", ["포맷", "格式", "格式", "フォーマット"]),
    ("Title", ["제목", "标题", "標題", "タイトル"]),
    ("Artist", ["아티스트", "艺人", "藝人", "アーティスト"]),
    ("Album", ["앨범", "专辑", "專輯", "アルバム"]),
    ("File", ["파일", "文件", "檔案", "ファイル"]),
    ("Size", ["크기", "大小", "大小", "サイズ"]),
    ("Codec", ["코덱", "编码", "編碼", "コーデック"]),
    ("Sample rate", ["샘플레이트", "采样率", "取樣率", "サンプルレート"]),
    ("Bit depth", ["비트 깊이", "位深", "位元深度", "ビット深度"]),
    ("Channels", ["채널", "声道", "聲道", "チャンネル"]),
    ("Bitrate", ["비트레이트", "码率", "位元率", "ビットレート"]),
    ("Year", ["연도", "年份", "年份", "年"]),
    ("Genre", ["장르", "流派", "類型", "ジャンル"]),
    ("Folder", ["폴더", "文件夹", "資料夾", "フォルダ"]),
    ("Modified", ["수정일", "修改日期", "修改日期", "更新日"]),
    ("Path", ["경로", "路径", "路徑", "パス"]),
    ("Find compatible tracks", ["어울리는 트랙 찾기", "查找可混音的曲目", "尋找可混音的曲目", "相性の良いトラックを探す"]),
    ("Stop mixing", ["믹스 종료", "停止混音参照", "停止混音參照", "ミックスを終了"]),
    ("Copy BPM & key", ["BPM 및 키 복사", "复制 BPM 与调性", "複製 BPM 與調性", "BPM とキーをコピー"]),
    ("Copy details", ["상세 정보 복사", "复制详细信息", "複製詳細資訊", "詳細をコピー"]),
    ("Copy error", ["오류 복사", "复制错误信息", "複製錯誤訊息", "エラーをコピー"]),
    ("Star", ["즐겨찾기", "加星标", "加星號", "スターを付ける"]),
    ("Unstar", ["즐겨찾기 해제", "取消星标", "取消星號", "スターを外す"]),
    ("Rate", ["평점 주기", "评分", "評分", "評価"]),
    ("Clear rating", ["평점 지우기", "清除评分", "清除評分", "評価を消去"]),
    ("Edit tags…", ["태그 편집…", "编辑标签…", "編輯標籤…", "タグを編集…"]),
    ("Re-analyze", ["다시 분석", "重新分析", "重新分析", "再分析"]),
    ("Copy file path", ["파일 경로 복사", "复制文件路径", "複製檔案路徑", "ファイルパスをコピー"]),
    ("Show in Finder", ["Finder에서 보기", "在访达中显示", "在 Finder 中顯示", "Finder で表示"]),
    ("Show in Explorer", ["탐색기에서 보기", "在资源管理器中显示", "在檔案總管中顯示", "エクスプローラーで表示"]),
    ("Show in folder", ["폴더에서 보기", "在文件夹中显示", "在資料夾中顯示", "フォルダで表示"]),
    ("Copy to tab", ["탭에 복사", "复制到标签页", "複製到分頁", "タブにコピー"]),
    ("Move to tab", ["탭으로 이동", "移动到标签页", "移動到分頁", "タブに移動"]),
    ("Remove", ["제거", "移除", "移除", "削除"]),
    ("Remove failed tracks", ["실패한 트랙 제거", "移除失败的曲目", "移除失敗的曲目", "失敗したトラックを削除"]),
    ("Click to copy", ["클릭하여 복사", "点击复制", "點擊複製", "クリックでコピー"]),
    ("Rating from file", ["파일의 평점", "文件自带评分", "檔案內建評分", "ファイルの評価"]),
    ("Add tag", ["태그 추가", "添加标签", "新增標籤", "タグを追加"]),
    ("Failed", ["실패", "失败", "失敗", "失敗"]),
    ("Update to {v}", ["{v} 업데이트", "更新到 {v}", "更新至 {v}", "{v} にアップデート"]),
    ("Updating… {p}%", ["업데이트 중… {p}%", "正在更新… {p}%", "正在更新… {p}%", "アップデート中… {p}%"]),
    ("Restart to update", ["재시작하여 업데이트", "重启以完成更新", "重新啟動以完成更新", "再起動してアップデート"]),
    ("Version {v}", ["버전 {v}", "版本 {v}", "版本 {v}", "バージョン {v}"]),
    ("Appearance", ["모양", "外观", "外觀", "外観"]),
    ("Theme", ["테마", "主题", "主題", "テーマ"]),
    ("System", ["시스템", "跟随系统", "跟隨系統", "システム"]),
    ("Dark", ["다크", "深色", "深色", "ダーク"]),
    ("Light", ["라이트", "浅色", "淺色", "ライト"]),
    ("Zoom", ["확대/축소", "缩放", "縮放", "ズーム"]),
    ("Language", ["언어", "语言", "語言", "言語"]),
    ("Keys", ["키", "调性", "調性", "キー"]),
    ("Key names", ["키 표기", "调名", "調名", "キー表記"]),
    ("Standard", ["기본", "标准", "標準", "標準"]),
    ("Sharps", ["샤프", "升号", "升記號", "シャープ"]),
    ("Flats", ["플랫", "降号", "降記號", "フラット"]),
    ("Key wheel", ["키 휠", "调性轮", "調性輪", "キーホイール"]),
    ("Tempo", ["템포", "速度", "速度", "テンポ"]),
    ("BPM range", ["BPM 범위", "BPM 范围", "BPM 範圍", "BPM 範囲"]),
    ("Auto", ["자동", "自动", "自動", "自動"]),
    ("Doubles or halves detected tempos to fit this range", ["감지된 템포를 이 범위에 맞게 2배 또는 절반으로 조정합니다", "将检测到的速度加倍或减半以落入此范围", "將偵測到的速度加倍或減半以落入此範圍", "検出したテンポを2倍または半分にしてこの範囲に収めます"]),
    ("Library", ["라이브러리", "资料库", "資料庫", "ライブラリ"]),
    ("Restore tabs on launch", ["실행 시 탭 복원", "启动时恢复标签页", "啟動時還原分頁", "起動時にタブを復元"]),
    ("Analysis threads", ["분석 스레드", "分析线程", "分析執行緒", "分析スレッド"]),
    ("Takes effect after restart", ["재시작 후 적용", "重启后生效", "重新啟動後生效", "再起動後に反映"]),
    ("Cache", ["캐시", "缓存", "快取", "キャッシュ"]),
    ("Clear", ["지우기", "清除", "清除", "消去"]),
    ("Ratings & tags", ["평점 및 태그", "评分与标签", "評分與標籤", "評価とタグ"]),
    ("Reset layout", ["레이아웃 초기화", "重置布局", "重設版面", "レイアウトをリセット"]),
    ("Updates", ["업데이트", "更新", "更新", "アップデート"]),
    ("Check automatically", ["자동으로 확인", "自动检查", "自動檢查", "自動で確認"]),
    ("Install automatically", ["자동으로 설치", "自动安装", "自動安裝", "自動でインストール"]),
    ("Check for Updates", ["업데이트 확인", "检查更新", "檢查更新", "アップデートを確認"]),
    ("Checking…", ["확인 중…", "正在检查…", "正在檢查…", "確認中…"]),
    ("Otodori is up to date", ["최신 버전입니다", "已是最新版本", "已是最新版本", "最新バージョンです"]),
    ("{v} is available", ["{v} 사용 가능", "{v} 现已推出", "{v} 現已推出", "{v} が利用可能です"]),
    ("Install", ["설치", "安装", "安裝", "インストール"]),
    ("Download", ["다운로드", "下载", "下載", "ダウンロード"]),
    ("Downloading…", ["다운로드 중…", "正在下载…", "正在下載…", "ダウンロード中…"]),
    ("{v} installed", ["{v} 설치됨", "已安装 {v}", "已安裝 {v}", "{v} をインストールしました"]),
    ("Restart", ["재시작", "重启", "重新啟動", "再起動"]),
    ("Open data folder", ["데이터 폴더 열기", "打开数据文件夹", "開啟資料夾", "データフォルダを開く"]),
    ("Save", ["저장", "保存", "儲存", "保存"]),
    ("Cancel", ["취소", "取消", "取消", "キャンセル"]),
    ("From file", ["파일에서", "来自文件", "來自檔案", "ファイルから"]),
    ("Add tags separated by commas", ["쉼표로 구분하여 태그 입력", "输入标签，用逗号分隔", "輸入標籤，以逗號分隔", "カンマ区切りでタグを入力"]),
    ("Suggestions", ["추천", "建议", "建議", "候補"]),
    ("{n} files", ["{n}개 파일", "{n} 个文件", "{n} 個檔案", "{n} ファイル"]),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_is_translated_and_keeps_placeholders() {
        for (en, t) in STRINGS {
            let holes: Vec<&str> = en.match_indices('{').map(|(i, _)| &en[i..i + en[i..].find('}').unwrap() + 1]).collect();
            for s in t {
                assert!(!s.is_empty(), "{en}");
                for h in &holes {
                    assert!(s.contains(h), "{en} → {s} lost {h}");
                }
            }
        }
    }
}

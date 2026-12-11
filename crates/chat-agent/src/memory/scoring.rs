//! 记忆打分 / 标签归并 / 淘汰规则 —— 旧数据迁移、全量再整理（consolidate_all）
//! 与运行时标签召回共用的规则层（方案 3.3 / 3.4 / 3.5）。

use chrono::{DateTime, Datelike, Utc};

/// 时间点 → 自然周粒度的时间段文本（「10月第4周」），旧数据迁移用。
pub fn natural_week(t: DateTime<Utc>) -> String {
    format!("{}月第{}周", t.month(), (t.day() - 1) / 7 + 1)
}

/// 时间点 → 相对时间段文本：近的用相对词，远的退回自然周。
/// 迁移时 now 传 recorded_at；轮转再整理时传当前时间。
pub fn period_text(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let days = (now - t).num_days();
    match days {
        d if d <= 1 => "今天".to_string(),
        d if d <= 3 => "最近两三天".to_string(),
        d if d <= 7 => "这周".to_string(),
        d if d <= 14 => "上周".to_string(),
        d if d <= 21 => "上上周".to_string(),
        d if d <= 45 => "上个月".to_string(),
        _ => natural_week(t),
    }
}

/// 规则重要性打分（1~5，LLM 失败时的兜底校正）：
/// 类型权重为主 + 关键话题加成/降权。「不吃香菜」「生病在吃药」一次即高分；
/// 「哈哈哈哈」「好的」一次即低分。
pub fn rule_importance(category: &str, text: &str) -> u8 {
    let t = text.to_lowercase();
    let mut score: u8 = match category {
        "生病" | "健康" => 5,
        "喜好" => 4,
        "习惯" => 3,
        _ => 2,
    };
    // 关键话题加成：健康/家人/人生大事类长期有效
    const HIGH: &[&str] = &[
        "生病", "发烧", "感冒", "住院", "输液", "过敏", "确诊", "手术", "药", "家人", "外婆",
        "奶奶", "爷爷", "爸妈", "辞职", "面试", "考试", "考研", "毕业",
    ];
    const LOW: &[&str] = &[
        "哈哈",
        "好的",
        "嗯",
        "哦",
        "在吗",
        "吃了吗",
        "晚安",
        "草",
        "666",
    ];
    if HIGH.iter().any(|k| t.contains(k)) {
        score = score.max(4);
    }
    // LOW 语气词只把「默认低分」的条目压到 1，不覆盖类别权威分
    // （否则「薇：哦」里的「哦」会把 生病=5 压成 1）
    if LOW.iter().any(|k| t.contains(k)) && score <= 2 {
        score = 1;
    }
    score.clamp(1, 5)
}

/// 近义标签 → 主标签归并表（3.4：防标签爆炸；运行时匹配与轮转归并共用同一张表）。
const TOPIC_MERGE: &[(&[&str], &str)] = &[
    (
        &[
            "感冒",
            "发烧",
            "咳嗽",
            "头疼",
            "不舒服",
            "生病",
            "药",
            "输液",
            "过敏",
            "住院",
            "疼",
        ],
        "生病",
    ),
    (
        &[
            "加班", "上班", "工作", "老板", "同事", "离职", "辞职", "offer", "升职", "项目", "甲方",
        ],
        "工作",
    ),
    (
        &[
            "考研", "考试", "学习", "复习", "上课", "论文", "作业", "期末", "挂科",
        ],
        "学习",
    ),
    (
        &[
            "对象",
            "男朋友",
            "女朋友",
            "分手",
            "吵架",
            "暗恋",
            "相亲",
            "结婚",
            "感情",
            "离婚",
        ],
        "感情",
    ),
    (
        &[
            "借钱", "穷", "破产", "欠", "工资", "赔", "花呗", "房租", "还款",
        ],
        "金钱",
    ),
    (&["熬夜", "失眠", "睡不着", "作息", "通宵"], "作息"),
    (&["外卖", "吃饭", "做饭", "好吃", "餐厅", "点菜"], "吃饭"),
    (&["游戏", "王者", "原神", "steam", "开黑"], "游戏"),
    (&["外婆", "奶奶", "爷爷", "爸妈", "家里", "家人"], "家人"),
];

/// 自由文本 → 主标签列表（旧数据迁移 / 规则兜底打标用）。
pub fn extract_topics(text: &str) -> Vec<String> {
    let t = text.to_lowercase();
    let mut out = vec![];
    for (keys, main) in TOPIC_MERGE {
        if keys.iter().any(|k| t.contains(k)) && !out.iter().any(|x| x == main) {
            out.push((*main).to_string());
        }
    }
    out
}

/// 自由标签列表归并为主标签（语义相近的合并、去重、去空）。
pub fn merge_topics(topics: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for t in topics {
        let tt = t.to_lowercase();
        let mut mapped: Option<&str> = None;
        for (keys, main) in TOPIC_MERGE {
            if tt.contains(main) || keys.iter().any(|k| tt.contains(k)) {
                mapped = Some(main);
                break;
            }
        }
        let m = mapped
            .map(|s| s.to_string())
            .unwrap_or_else(|| t.trim().to_string());
        if !m.is_empty() && !out.contains(&m) {
            out.push(m);
        }
    }
    out
}

/// 当前话题与记忆标签是否相关（本地字符串匹配，不调 LLM）。
pub fn topics_hit(current: &[String], stored: &[String]) -> bool {
    current.iter().any(|c| {
        let c = c.to_lowercase();
        !c.is_empty()
            && stored.iter().any(|s| {
                let s = s.to_lowercase();
                s.contains(&c) || c.contains(&s)
            })
    })
}

/// 淘汰分：importance × 复现次数加权 − 时间衰减（半衰期 30 天）。
pub fn evict_score(
    time: DateTime<Utc>,
    importance: u8,
    seen_count: u32,
    now: DateTime<Utc>,
) -> f32 {
    let age_days = (now - time).max(chrono::Duration::zero()).num_days() as f32;
    importance as f32 + (seen_count.min(5) as f32) * 0.5 - age_days / 30.0
}

/// 淘汰线：低重要（≤2）且只出现一次且距今 > 7 天 → 直接丢弃。
pub fn should_drop(
    time: DateTime<Utc>,
    importance: u8,
    seen_count: u32,
    now: DateTime<Utc>,
) -> bool {
    importance <= 2 && seen_count <= 1 && (now - time).num_days() > 7
}

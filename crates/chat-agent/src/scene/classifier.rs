//! 场景分类器 —— 纯规则打分。
//!
//! 每条消息依次对 7 个场景打分，最高者胜出。
//! 冲突/吵架场景有专门的"升级检测"（连续负面 → 直接 Conflict）。

use crate::types::{ChatMessage, Scene, SceneWeight};

/// 单条规则。
#[derive(Debug, Clone)]
pub struct SceneRule {
    pub scene: Scene,
    /// 关键词命中 +N 分。
    pub keywords: Vec<(Vec<&'static str>, i32)>,
    /// 每条附加条件（可空）。
    pub bonus: i32,
}

impl Scene {
    pub fn as_str(&self) -> &'static str {
        match self {
            Scene::Chat => "chat",
            Scene::Work => "work",
            Scene::DeepTopic => "deep_topic",
            Scene::Conflict => "conflict",
            Scene::Emotional => "emotional",
            Scene::Plan => "plan",
            Scene::Announcement => "announcement",
        }
    }
}

pub struct SceneClassifier {
    pub rules: Vec<SceneRule>,
    /// 冲突升级记忆（按 room_id+speaker_id 记录连续负面计数）。
    conflict_counter: parking_lot::Mutex<std::collections::HashMap<String, u32>>,
}

impl SceneClassifier {
    pub fn default_rules() -> Self {
        Self {
            rules: vec![
                SceneRule {
                    scene: Scene::Work,
                    keywords: vec![
                        (
                            vec![
                                "项目",
                                "方案",
                                "文档",
                                "PPT",
                                "需求",
                                "评审",
                                "改完没",
                                "客户",
                                "截止",
                                "deadline",
                                "周报",
                                "日报",
                                "汇报",
                                "对接",
                            ],
                            4,
                        ),
                        (
                            vec!["Bug", "bug", "修复", "上线", "发布", "测试", "代码", "接口"],
                            3,
                        ),
                        (vec!["收到", "好的", "辛苦了"], 1),
                    ],
                    bonus: 0,
                },
                SceneRule {
                    scene: Scene::Chat,
                    keywords: vec![
                        (
                            vec![
                                "哈哈", "嘿嘿", "嘻嘻", "😂", "🤣", "😆", "笑死", "离谱", "绝了",
                            ],
                            3,
                        ),
                        (
                            vec!["在吗", "干嘛", "吃了吗", "睡了吗", "周末", "今天", "昨天"],
                            2,
                        ),
                        (vec!["哈哈哈哈", "好呀", "嗯嗯", "好嘞"], 1),
                    ],
                    bonus: 2, // 闲聊默认场景
                },
                SceneRule {
                    scene: Scene::DeepTopic,
                    keywords: vec![
                        (
                            vec![
                                "为什么",
                                "本质",
                                "根本",
                                "其实",
                                "我觉得",
                                "你觉得呢",
                                "看法",
                                "观点",
                                "思考",
                                "哲学",
                                "意义",
                            ],
                            4,
                        ),
                        (
                            vec!["讨论一下", "说说", "分析一下", "对比", "区别", "关系"],
                            3,
                        ),
                        (vec!["一方面", "另一方面", "不过", "但是", "然而"], 2),
                    ],
                    bonus: 0,
                },
                SceneRule {
                    scene: Scene::Conflict,
                    keywords: vec![
                        (
                            vec!["你烦不烦", "闭嘴", "滚", "有病", "傻逼", "操", "草"],
                            8,
                        ),
                        (
                            vec![
                                "算了",
                                "随便你",
                                "爱怎样怎样",
                                "不想说了",
                                "懒得理你",
                                "呵呵",
                            ],
                            5,
                        ),
                        (
                            vec!["你什么意思", "你是不是", "你什么态度", "至于吗", "过分了"],
                            4,
                        ),
                        (vec!["对不起", "抱歉", "我错了"], -6), // 道歉 = 不是吵架
                    ],
                    bonus: 0,
                },
                SceneRule {
                    scene: Scene::Emotional,
                    keywords: vec![
                        (
                            vec![
                                "好累",
                                "好难",
                                "好烦",
                                "好难过",
                                "想哭",
                                "崩溃",
                                "扛不住",
                                "压力",
                                "焦虑",
                                "emo",
                            ],
                            5,
                        ),
                        (
                            vec!["不开心", "心情不好", "郁闷", "委屈", "孤独", "失落", "无奈"],
                            4,
                        ),
                        (vec!["安慰", "抱抱", "想找人说", "说说话"], 3),
                    ],
                    bonus: 0,
                },
                SceneRule {
                    scene: Scene::Plan,
                    keywords: vec![
                        (
                            vec![
                                "有空吗",
                                "约一下",
                                "要不要",
                                "去不去",
                                "一起",
                                "吃饭",
                                "看电影",
                                "逛街",
                                "旅游",
                            ],
                            4,
                        ),
                        (
                            vec![
                                "周末", "明天", "后天", "下周", "几点", "哪里", "方案 A", "方案 B",
                            ],
                            3,
                        ),
                        (vec!["定个时间", "安排一下", "计划", "准备"], 2),
                    ],
                    bonus: 0,
                },
                SceneRule {
                    scene: Scene::Announcement,
                    keywords: vec![
                        (
                            vec![
                                "通知",
                                "公告",
                                "大家",
                                "所有人",
                                "全员",
                                "提醒一下",
                                "注意了",
                            ],
                            4,
                        ),
                        (vec!["明天开会", "放假", "停服", "升级"], 3),
                    ],
                    bonus: 0,
                },
            ],
            conflict_counter: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn classify(&self, msg: &ChatMessage, group_context: &[ChatMessage]) -> Scene {
        self.score_all(msg, group_context)
            .into_iter()
            .max_by_key(|(_, s)| *s)
            .map(|(sc, _)| sc)
            .unwrap_or(Scene::Chat)
    }

    /// 全部场景的原始得分（不归一化）。
    pub fn score_all(&self, msg: &ChatMessage, group_context: &[ChatMessage]) -> Vec<(Scene, i32)> {
        let text = &msg.content;
        let lower = text.to_lowercase();
        let mut scores: Vec<(Scene, i32)> = vec![];

        for rule in &self.rules {
            let mut score = rule.bonus;
            for (kws, pts) in &rule.keywords {
                for kw in kws {
                    if lower.contains(&kw.to_lowercase()) || text.contains(*kw) {
                        score += pts;
                    }
                }
            }
            scores.push((rule.scene, score));
        }

        // 群聊场景加权：Announcement 在群聊中有额外权重
        // ⚠ 只有公告关键词真实命中（原始分 > bonus 0）才享受加成，
        //   否则无关键词的普通群消息会被 +3 抬成「群公告」→ 回复直接为空（不发消息）。
        if msg.is_group {
            if let Some(s) = scores.iter_mut().find(|(sc, _)| *sc == Scene::Announcement) {
                if s.1 > 0 {
                    s.1 += 3;
                }
            }
        }

        // 冲突升级检测：连续两条高分 Conflict 直接提升权重
        let conflict_score = scores
            .iter()
            .find(|(s, _)| *s == Scene::Conflict)
            .map(|(_, v)| *v)
            .unwrap_or(0);
        let key = msg
            .room_id
            .clone()
            .unwrap_or_else(|| msg.speaker_id.clone());
        if conflict_score >= 8 {
            let mut map = self.conflict_counter.lock();
            let counter = map.entry(key.clone()).or_insert(0);
            *counter += 1;
            if *counter >= 2 {
                // 升级：Conflict 分数翻倍
                if let Some(s) = scores.iter_mut().find(|(sc, _)| *sc == Scene::Conflict) {
                    s.1 *= 2;
                }
            }
        } else {
            // 非冲突消息清零
            let mut map = self.conflict_counter.lock();
            map.insert(key, 0);
        }

        // 群聊去重辅助：如果最近 3 条都是闲聊，强制 Chat
        if msg.is_group && !group_context.is_empty() {
            let recent: Vec<&ChatMessage> = group_context.iter().rev().take(3).collect();
            let all_chatty = recent.iter().all(|m| {
                let t = m.content.to_lowercase();
                t.contains("哈哈") || t.contains("好的") || t.contains("收到") || t.len() < 10
            });
            if all_chatty {
                if let Some(s) = scores.iter_mut().find(|(sc, _)| *sc == Scene::Chat) {
                    s.1 += 5;
                }
            }
        }

        scores
    }

    /// 归一化场景权重（softmax，温度压低差异，允许多场景共存）。
    /// 返回降序排列，权重相加为 1。
    pub fn weights(&self, msg: &ChatMessage, group_context: &[ChatMessage]) -> Vec<SceneWeight> {
        let scores = self.score_all(msg, group_context);
        let max = scores.iter().map(|(_, s)| *s).max().unwrap_or(0) as f32;
        // 温度越大越"平均"：6 意味着 6 分的差距只差 e^-1，不会一边倒。
        let temp = 6.0f32;
        let exps: Vec<f32> = scores
            .iter()
            .map(|(_, s)| ((*s as f32 - max) / temp).exp())
            .collect();
        let sum: f32 = exps.iter().sum();
        let n = scores.len().max(1) as f32;

        let mut out: Vec<SceneWeight> = scores
            .into_iter()
            .zip(exps)
            .map(|((scene, score), e)| SceneWeight {
                scene,
                weight: if sum > 0.0 { e / sum } else { 1.0 / n },
                score,
            })
            .collect();
        out.sort_by(|a, b| {
            b.weight
                .partial_cmp(&a.weight)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out
    }
}

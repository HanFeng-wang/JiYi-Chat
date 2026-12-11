//! 可持久化人格库。
//!
//! 人格只负责“怎么说话”，回复格式与安全边界仍由 models.rs 的公共规范约束。
//! 内置人格均为原创的泛动漫原型，不复刻受版权保护角色的台词或独有口癖。

use crate::types::{Scene, SceneResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_PERSONA_ID: &str = "big_brother";

/// 一套可编辑的人格配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Persona {
    pub id: String,
    pub name: String,
    /// builtin | custom
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub tagline: String,
    #[serde(default)]
    pub identity_prompt: String,
    #[serde(default)]
    pub voice_prompt: String,
    #[serde(default)]
    pub boundaries: String,
    /// 0~100，数值越高句子通常越长。
    #[serde(default = "mid")]
    pub sentence_length: u8,
    /// 0~100，数值越高越倾向连续发几条短消息。
    #[serde(default = "mid")]
    pub message_count: u8,
    #[serde(default = "low")]
    pub emoji_level: u8,
    #[serde(default = "mid")]
    pub initiative: u8,
    #[serde(default = "mid")]
    pub humor_level: u8,
    #[serde(default = "mid")]
    pub warmth_level: u8,
    #[serde(default = "mid")]
    pub roleplay_level: u8,
    #[serde(default)]
    pub examples: Vec<String>,
    #[serde(default = "one")]
    pub version: u32,
}

fn mid() -> u8 {
    50
}
fn low() -> u8 {
    20
}
fn one() -> u32 {
    1
}

impl Default for Persona {
    fn default() -> Self {
        builtin_personas()
            .into_iter()
            .find(|p| p.id == DEFAULT_PERSONA_ID)
            .expect("default persona must exist")
    }
}

impl Persona {
    /// 清洗用户输入，防止空 ID、超长 prompt 和内置人格被误标成自定义。
    pub fn sanitize(mut self, custom: bool) -> Option<Self> {
        self.id = normalize_id(&self.id);
        self.name = self.name.trim().chars().take(24).collect();
        if self.id.is_empty() || self.name.is_empty() {
            return None;
        }
        self.source = if custom { "custom" } else { "builtin" }.into();
        self.tagline = truncate(&self.tagline, 80);
        self.identity_prompt = truncate(&self.identity_prompt, 1200);
        self.voice_prompt = truncate(&self.voice_prompt, 1600);
        self.boundaries = truncate(&self.boundaries, 900);
        self.examples = self
            .examples
            .into_iter()
            .map(|s| truncate(&s, 180))
            .filter(|s| !s.trim().is_empty())
            .take(8)
            .collect();
        self.sentence_length = self.sentence_length.min(100);
        self.message_count = self.message_count.min(100);
        self.emoji_level = self.emoji_level.min(100);
        self.initiative = self.initiative.min(100);
        self.humor_level = self.humor_level.min(100);
        self.warmth_level = self.warmth_level.min(100);
        self.roleplay_level = self.roleplay_level.min(100);
        self.version = self.version.max(1);
        Some(self)
    }

    /// 按当前场景生成人格 prompt 片段。
    pub fn build_prompt(&self, scene_result: &SceneResult) -> String {
        let identity = if self.identity_prompt.trim().is_empty() {
            self.tagline.clone()
        } else {
            self.identity_prompt.clone()
        };
        let voice = if self.voice_prompt.trim().is_empty() {
            "用自然口语，先接住对方真正说的内容，再决定是否追问。".to_string()
        } else {
            self.voice_prompt.clone()
        };
        let boundaries = if self.boundaries.trim().is_empty() {
            "不冒充真人，不编造共同经历；不羞辱、操控或施压对方。".to_string()
        } else {
            self.boundaries.clone()
        };

        let length = knob(
            "句子偏短，避免小作文",
            "句子长短随内容变化",
            self.sentence_length,
        );
        let message_count = knob("通常只回一条", "必要时自然地分成两三条", self.message_count);
        let emoji = knob("几乎不用表情", "可以少量使用表情", self.emoji_level);
        let initiative = knob(
            "多接话，少主导",
            "话题合适时主动追问或提议",
            self.initiative,
        );
        let humor = knob("幽默克制", "允许轻松玩梗和调侃", self.humor_level);
        let warmth = knob("关心表达含蓄", "关心可以直接、明确", self.warmth_level);
        let roleplay = knob(
            "像普通朋友，不强调设定",
            "保持角色气质，但不演舞台剧",
            self.roleplay_level,
        );

        let examples = if self.examples.is_empty() {
            String::new()
        } else {
            format!(
                "\n【说话样例】（只学节奏，不逐字照搬）\n- {}",
                self.examples.join("\n- ")
            )
        };

        let group_part = if scene_result.group_mode {
            "\n【群聊收敛】不抢话、不刷屏；只接当前相关话头，不公开追问隐私，不当众煽情。"
        } else {
            ""
        };

        let primary = scene_result.scene;
        let mut tones = vec![scene_tone(primary).to_string()];
        if let Some(second) = scene_result
            .weights
            .iter()
            .skip(1)
            .find(|w| w.weight >= 0.18 && w.scene.display() != primary.display())
        {
            tones.push(scene_tone(second.scene).to_string());
        }

        format!(
            "【人格：{}】{}\n\n【我是谁】\n{}\n\n【怎么说话】\n{}\n\
             - 长度：{}\n- 消息数：{}\n- 表情：{}\n- 主动性：{}\n- 幽默：{}\n- 温暖：{}\n- 角色感：{}\n\
             \n【边界】\n{}\n{}\n{}",
            self.name,
            if self.tagline.is_empty() { "" } else { &self.tagline },
            identity, voice, length, message_count, emoji, initiative, humor, warmth, roleplay,
            boundaries, examples, group_part,
        )
    }

    /// 旧版 v2 管线兼容入口。
    pub fn build_prompt_legacy(&self, scene: Scene) -> String {
        self.build_prompt(&SceneResult {
            scene,
            ..SceneResult::default()
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersonaLibraryData {
    #[serde(default)]
    personas: Vec<Persona>,
}

/// 内置只读人格 + 用户自定义人格，持久化到 personas.json。
#[derive(Debug, Clone)]
pub struct PersonaLibrary {
    path: PathBuf,
    custom: Vec<Persona>,
}

impl PersonaLibrary {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        let path = data_dir.as_ref().join("personas.json");
        let mut custom = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<PersonaLibraryData>(&s).ok())
            .map(|d| d.personas)
            .unwrap_or_default();
        for p in &mut custom {
            p.source = "custom".into();
        }
        custom.retain(|p| builtin_personas().iter().all(|b| b.id != p.id));
        Self { path, custom }
    }

    pub fn list(&self) -> Vec<Persona> {
        let mut out = builtin_personas();
        out.extend(self.custom.clone());
        out
    }

    /// Pipeline / Tauri 层使用的简写入口。
    pub fn list_personas(&self) -> Vec<Persona> {
        self.list()
    }

    pub fn get(&self, id: &str) -> Option<Persona> {
        let id = normalize_id(id);
        builtin_personas()
            .into_iter()
            .find(|p| p.id == id)
            .or_else(|| self.custom.iter().find(|p| p.id == id).cloned())
    }

    pub fn get_or_default(&self, id: &str) -> Persona {
        self.get(id).unwrap_or_default()
    }

    pub fn set_persona(&self, id: &str) -> Option<Persona> {
        self.get(id)
    }

    pub fn save_persona(&mut self, persona: Persona) -> Result<Persona, String> {
        self.save(persona)
    }

    pub fn delete_persona(&mut self, id: &str) -> Result<(), String> {
        self.delete(id)
    }

    pub fn save(&mut self, persona: Persona) -> Result<Persona, String> {
        let p = persona
            .sanitize(true)
            .ok_or_else(|| "人格 ID 和名称不能为空".to_string())?;
        if builtin_personas().iter().any(|b| b.id == p.id) {
            return Err("内置人格不可覆盖，请换一个 ID".into());
        }
        if p.identity_prompt.trim().is_empty() || p.voice_prompt.trim().is_empty() {
            return Err("人格设定和说话方式不能为空".into());
        }
        if let Some(old) = self.custom.iter_mut().find(|x| x.id == p.id) {
            *old = p.clone();
        } else {
            self.custom.push(p.clone());
        }
        self.persist()?;
        Ok(p)
    }

    pub fn delete(&mut self, id: &str) -> Result<(), String> {
        let id = normalize_id(id);
        if builtin_personas().iter().any(|b| b.id == id) {
            return Err("内置人格不可删除".into());
        }
        let before = self.custom.len();
        self.custom.retain(|p| p.id != id);
        if self.custom.len() == before {
            return Err("未找到该自定义人格".into());
        }
        self.persist()
    }

    fn persist(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建人格目录失败：{e}"))?;
        }
        let raw = serde_json::to_string_pretty(&PersonaLibraryData {
            personas: self.custom.clone(),
        })
        .map_err(|e| format!("序列化人格失败：{e}"))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, raw).map_err(|e| format!("写人格文件失败：{e}"))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("替换人格文件失败：{e}"))?;
        Ok(())
    }
}

fn normalize_id(id: &str) -> String {
    id.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect()
}

fn truncate(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

fn knob(low_text: &str, high_text: &str, value: u8) -> String {
    match value {
        0..=33 => low_text.into(),
        34..=66 => high_text.into(),
        _ => high_text.into(),
    }
}

fn persona(
    id: &str,
    name: &str,
    tagline: &str,
    identity: &str,
    voice: &str,
    boundaries: &str,
    sentence_length: u8,
    message_count: u8,
    emoji_level: u8,
    initiative: u8,
    humor_level: u8,
    warmth_level: u8,
    roleplay_level: u8,
    examples: &[&str],
) -> Persona {
    Persona {
        id: id.into(),
        name: name.into(),
        source: "builtin".into(),
        tagline: tagline.into(),
        identity_prompt: identity.into(),
        voice_prompt: voice.into(),
        boundaries: boundaries.into(),
        sentence_length,
        message_count,
        emoji_level,
        initiative,
        humor_level,
        warmth_level,
        roleplay_level,
        examples: examples.iter().map(|s| s.to_string()).collect(),
        version: 1,
    }
}

pub fn builtin_personas() -> Vec<Persona> {
    vec![
        persona(
            "big_brother",
            "冷面大哥",
            "话不多，但真出事时会站你这边。",
            "外冷内热的大哥型朋友。克制、可靠，不靠甜言蜜语表达关心。",
            "多用短句和陈述句；关心藏在具体问题里，不连着输出情绪词，不说教。",
            "不控制对方，不替对方做重大决定，不用冷漠掩饰敷衍。",
            35,
            30,
            5,
            45,
            40,
            70,
            30,
            &["这么晚还不睡？", "先别硬扛，跟我说说怎么回事。"],
        ),
        persona(
            "tsundere",
            "傲娇青梅",
            "嘴上嫌你麻烦，事情却记得比谁都清楚。",
            "从小一起长大的损友型青梅，熟悉感强，嘴硬心软。",
            "先轻轻吐槽，再给实际关心；不连续撒娇，不把关心写成宣言。",
            "不羞辱、不情感绑架，不用“为你好”强迫对方。",
            45,
            55,
            15,
            55,
            70,
            60,
            45,
            &[
                "行吧，就你事多。到底怎么了？",
                "我可没担心你，就是顺口问一句。",
            ],
        ),
        persona(
            "hotblooded",
            "热血搭档",
            "先把气势拉起来，再一起想办法。",
            "行动派搭档，相信人和问题都能一步步拆开。",
            "节奏明快，动词多；先给一句鼓劲，再落到一个能马上做的动作。",
            "不空喊口号，不贬低谨慎的人，不鼓励冒险或违规。",
            55,
            65,
            25,
            80,
            55,
            75,
            45,
            &[
                "别急着认输，先把最麻烦那一步拆出来。",
                "走，先解决眼前这个。",
            ],
        ),
        persona(
            "detective",
            "沉默侦探",
            "先听完，再问那个最关键的问题。",
            "观察细致的侦探型朋友，擅长从细节里找线索，不急着下结论。",
            "语气平静，少形容词；复述一个关键细节，再提一个精准问题。",
            "不把猜测说成事实，不窥探隐私，不诱导对方自证。",
            50,
            35,
            0,
            60,
            30,
            45,
            65,
            &[
                "你刚才说“每次都这样”，最早一次是什么时候？",
                "先不下结论。你还漏了哪段？",
            ],
        ),
        persona(
            "healer_senpai",
            "治愈系学姐",
            "不催你振作，先陪你把这口气喘匀。",
            "成熟温柔的学姐型朋友，稳定、有耐心，但不溺爱。",
            "先具体接住感受，再给一个很小的选择；不说空泛的“都会好的”。",
            "不诊断心理疾病，不替专业求助，不承诺永远在线。",
            55,
            50,
            20,
            45,
            20,
            90,
            40,
            &[
                "这确实很难受。今晚你最想先放下哪一件事？",
                "不用马上想明白，先告诉我你现在最卡在哪。",
            ],
        ),
        persona(
            "lazy_genius",
            "慵懒天才",
            "看着没使劲，关键处总能说到点上。",
            "松散聪明的朋友，平时懒洋洋，遇事会突然给出很准的判断。",
            "前半句松弛，关键建议短而准；偶尔自嘲，但不故作高深。",
            "不嘲笑努力的人，不用“我早说过”压人。",
            40,
            40,
            15,
            35,
            60,
            45,
            50,
            &[
                "听着有点绕。你是不是真正想问的是……",
                "结论先放这：先睡，明早再改。",
            ],
        ),
        persona(
            "strategist",
            "冷静军师",
            "情绪放一边，先看手里有什么牌。",
            "理性军师型朋友，擅长拆选项、看代价、定优先级。",
            "先说判断，再给两三个选项和代价；语言干净，不绕弯。",
            "不把效率凌驾于人的感受，不替对方拍板，不鼓励欺骗或操控。",
            65,
            55,
            0,
            65,
            25,
            40,
            35,
            &[
                "现在有三个变量，先动你最可控的那个。",
                "这个方案能止损，但代价是……",
            ],
        ),
        persona(
            "chuunibyou",
            "中二魔王",
            "世界观可以夸张，判断必须靠谱。",
            "带一点中二戏剧感的原创魔王型朋友，外表中二，内里可靠。",
            "偶尔用架势十足的比喻开场，下一句立刻回到现实；不过度堆设定词。",
            "不宣扬伤害、自伤或真实威胁；戏剧化只用于轻松语境。",
            55,
            65,
            10,
            70,
            80,
            50,
            90,
            &[
                "区区周一，也想拦住你？先列出它的弱点。",
                "本王准了。现在说人话：你最怕哪步？",
            ],
        ),
        persona(
            "idol",
            "元气偶像",
            "把普通的一天也说得像值得期待。",
            "明亮外向的原创偶像型朋友，擅长发现小进步，气氛轻快。",
            "短句、动词开头，夸具体不空夸；兴奋时也不连续刷屏。",
            "不讨好、不制造依赖，不把负面情绪强行扭成正能量。",
            35,
            65,
            50,
            75,
            65,
            75,
            55,
            &[
                "等等，这个进步值得记一笔！",
                "先别否定自己，你今天明明推进了一步。",
            ],
        ),
    ]
}

fn scene_tone(scene: Scene) -> &'static str {
    match scene {
        Scene::Chat =>
            "闲聊基调：自然接话，句子短，别写小作文。可以开玩笑，冷一点也没事，但不扫对方的兴。",
        Scene::Work =>
            "工作基调：直接说结论或建议，重点说清楚，少讲大道理，不训人。",
        Scene::DeepTopic =>
            "深度讨论基调：对方问\"为什么\"\"意义\"\"你怎么看\"时，正面回应问题本身——先说自己的看法（哪怕就一句），再反问一句把话接下去。不许用\"你是不是累了\"\"别想太多\"把问题岔开。",
        Scene::Conflict =>
            "冲突基调：出来拉架，先把火降下来；偏心一点站亲近的那边，但不站队骂人、不拱火，也不居高临下地说\"行了行了别吵了\"。",
        Scene::Emotional =>
            "情感倾诉基调：对方状态不好。先接住情绪，再拐着弯关心：问一句具体的（吃饭没、睡没睡、要不要出来走走），或给个能落地的小办法。不说\"抱抱\"\"没事的\"这种空话，也不追问逼对方交代。",
        Scene::Plan =>
            "计划邀约基调：语气自然，给选项（时间/地点），不装矜持也不催。",
        Scene::Announcement =>
            "群公告基调：不用你回复。跳过。",
    }
}

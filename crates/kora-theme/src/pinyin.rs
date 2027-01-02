//! Lightweight, zero-dependency Chinese Pinyin initials & full-pinyin matcher
//! for instant App Launcher search without switching input methods.
//!
//! Examples:
//! - Typing `hh` or `hhllq` matches `火狐浏览器`
//! - Typing `zd` matches `终端` / `终端模拟器`
//! - Typing `wjgl` matches `文件管理器`
//! - Typing `xtsz` matches `系统设置`

/// Look up the lowercase ASCII Pinyin reading for common CJK desktop/UI Hanzi.
/// Returns `None` for non-CJK characters or rare unmapped Hanzi.
#[must_use]
pub fn hanzi_to_pinyin(ch: char) -> Option<&'static str> {
    if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
        if let Ok(idx) = PINYIN_TABLE.binary_search_by_key(&ch, |&(c, _)| c) {
            return Some(PINYIN_TABLE[idx].1);
        }
    }
    None
}

/// Extract lowercase Pinyin initials for a mixed ASCII + Chinese string.
///
/// ASCII words contribute their first letter (after separators/camelCase) plus
/// full ASCII alphanumeric characters are preserved in `pinyin_full`.
#[must_use]
pub fn pinyin_initials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_is_word = false;
    for ch in input.chars() {
        if let Some(py) = hanzi_to_pinyin(ch) {
            if let Some(first) = py.chars().next() {
                out.push(first);
            }
            prev_is_word = false;
        } else if ch.is_ascii_alphanumeric() {
            if !prev_is_word || ch.is_ascii_uppercase() {
                out.push(ch.to_ascii_lowercase());
            }
            prev_is_word = true;
        } else {
            prev_is_word = false;
        }
    }
    out
}

/// Expand Chinese Hanzi in `input` to lowercase full Pinyin (preserving ASCII).
#[must_use]
pub fn pinyin_full(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for ch in input.chars() {
        if let Some(py) = hanzi_to_pinyin(ch) {
            out.push_str(py);
        } else if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

/// Score a match of `query` against `haystack` (name, ID, comment, etc.).
/// Lower score is better (`Some(0)` = exact prefix); `None` = no match.
#[must_use]
pub fn score_match(haystack: &str, query_lower: &str) -> Option<u32> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let lower = haystack.to_lowercase();
    if lower.starts_with(query_lower) {
        return Some(0);
    }
    if lower.contains(query_lower) {
        return Some(10);
    }

    // Only compute Pinyin when query is ASCII letters/digits and haystack contains CJK
    if query_lower.is_ascii() && haystack.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
        let initials = pinyin_initials(haystack);
        if initials.starts_with(query_lower) {
            return Some(15);
        }
        if initials.contains(query_lower) {
            return Some(25);
        }
        let full = pinyin_full(haystack);
        if full.starts_with(query_lower) {
            return Some(20);
        }
        if full.contains(query_lower) {
            return Some(35);
        }
    }

    // Ordered fuzzy subsequence fallback for ASCII queries (e.g. `ffx` -> `Firefox`)
    if query_lower.len() >= 2 {
        let mut q_chars = query_lower.chars();
        let mut cur = q_chars.next()?;
        for c in lower.chars() {
            if c == cur {
                if let Some(next) = q_chars.next() {
                    cur = next;
                } else {
                    return Some(60);
                }
            }
        }
    }
    None
}

/// Sorted (by Unicode codepoint) lookup table covering common Chinese desktop,
/// Linux/Debian application, system settings, office, media, and utility Hanzi.
const PINYIN_TABLE: &[(char, &str)] = &[
    ('一', "yi"), ('丁', "ding"), ('七', "qi"), ('万', "wan"), ('三', "san"),
    ('上', "shang"), ('下', "xia"), ('不', "bu"), ('与', "yu"), ('专', "zhuan"),
    ('世', "shi"), ('业', "ye"), ('东', "dong"), ('丝', "si"), ('两', "liang"),
    ('个', "ge"), ('中', "zhong"), ('串', "chuan"), ('临', "lin"), ('为', "wei"),
    ('主', "zhu"), ('义', "yi"), ('乎', "hu"), ('乐', "le"), ('习', "xi"),
    ('书', "shu"), ('买', "mai"), ('乱', "luan"), ('云', "yun"), ('互', "hu"),
    ('五', "wu"), ('交', "jiao"), ('产', "chan"), ('享', "xiang"), ('京', "jing"),
    ('亮', "liang"), ('人', "ren"), ('什', "shen"), ('今', "jin"), ('介', "jie"),
    ('从', "cong"), ('仓', "cang"), ('代', "dai"), ('令', "ling"), ('以', "yi"),
    ('仪', "yi"), ('件', "jian"), ('任', "ren"), ('份', "fen"), ('企', "qi"),
    ('休', "xiu"), ('众', "zhong"), ('优', "you"), ('会', "hui"), ('伟', "wei"),
    ('传', "chuan"), ('位', "wei"), ('低', "di"), ('住', "zhu"), ('体', "ti"),
    ('作', "zuo"), ('你', "ni"), ('使', "shi"), ('例', "li"), ('供', "gong"),
    ('依', "yi"), ('便', "bian"), ('保', "bao"), ('信', "xin"), ('修', "xiu"),
    ('倍', "bei"), ('倒', "dao"), ('借', "jie"), ('值', "zhi"), ('倾', "qing"),
    ('假', "jia"), ('停', "ting"), ('健', "jian"), ('像', "xiang"), ('元', "yuan"),
    ('充', "chong"), ('先', "xian"), ('光', "guang"), ('克', "ke"), ('免', "mian"),
    ('全', "quan"), ('八', "ba"), ('公', "gong"), ('六', "liu"), ('共', "gong"),
    ('关', "guan"), ('兴', "xing"), ('其', "qi"), ('具', "ju"), ('典', "dian"),
    ('兼', "jian"), ('内', "nei"), ('册', "ce"), ('再', "zai"), ('写', "xie"),
    ('农', "nong"), ('决', "jue"), ('净', "jing"), ('准', "zhun"), ('减', "jian"),
    ('几', "ji"), ('出', "chu"), ('击', "ji"), ('函', "han"), ('分', "fen"),
    ('切', "qie"), ('刊', "kan"), ('划', "hua"), ('列', "lie"), ('创', "chuang"),
    ('初', "chu"), ('删', "shan"), ('利', "li"), ('别', "bie"), ('到', "dao"),
    ('制', "zhi"), ('刷', "shua"), ('刻', "ke"), ('前', "qian"), ('剪', "jian"),
    ('副', "fu"), ('力', "li"), ('功', "gong"), ('加', "jia"), ('务', "wu"),
    ('动', "dong"), ('助', "zhu"), ('努', "nu"), ('劳', "lao"), ('勾', "gou"),
    ('包', "bao"), ('化', "hua"), ('北', "bei"), ('匙', "shi"), ('区', "qu"),
    ('十', "shi"), ('千', "qian"), ('升', "sheng"), ('午', "wu"), ('半', "ban"),
    ('华', "hua"), ('协', "xie"), ('单', "dan"), ('南', "nan"), ('博', "bo"),
    ('占', "zhan"), ('卡', "ka"), ('卫', "wei"), ('印', "yin"), ('即', "ji"),
    ('卷', "juan"), ('卸', "xie"), ('厂', "chang"), ('历', "li"), ('压', "ya"),
    ('原', "yuan"), ('去', "qu"), ('参', "can"), ('又', "you"), ('双', "shuang"),
    ('反', "fan"), ('发', "fa"), ('取', "qu"), ('受', "shou"), ('变', "bian"),
    ('口', "kou"), ('古', "gu"), ('另', "ling"), ('只', "zhi"), ('叫', "jiao"),
    ('可', "ke"), ('台', "tai"), ('右', "you"), ('号', "hao"), ('司', "si"),
    ('各', "ge"), ('合', "he"), ('同', "tong"), ('名', "ming"), ('后', "hou"),
    ('向', "xiang"), ('听', "ting"), ('启', "qi"), ('吸', "xi"), ('告', "gao"),
    ('周', "zhou"), ('味', "wei"), ('呼', "hu"), ('命', "ming"), ('和', "he"),
    ('品', "pin"), ('响', "xiang"), ('哔', "bi"), ('哥', "ge"), ('哩', "li"),
    ('哲', "zhe"), ('商', "shang"), ('嘉', "jia"), ('器', "qi"), ('四', "si"),
    ('回', "hui"), ('因', "yin"), ('团', "tuan"), ('园', "yuan"), ('固', "gu"),
    ('国', "guo"), ('图', "tu"), ('圆', "yuan"), ('圈', "quan"), ('土', "tu"),
    ('在', "zai"), ('地', "di"), ('场', "chang"), ('址', "zhi"), ('均', "jun"),
    ('块', "kuai"), ('型', "xing"), ('域', "yu"), ('培', "pei"), ('基', "ji"),
    ('堂', "tang"), ('堆', "dui"), ('墙', "qiang"), ('增', "zeng"), ('墨', "mo"),
    ('壁', "bi"), ('士', "shi"), ('声', "sheng"), ('壳', "ke"), ('处', "chu"),
    ('备', "bei"), ('复', "fu"), ('外', "wai"), ('多', "duo"), ('夜', "ye"),
    ('大', "da"), ('天', "tian"), ('太', "tai"), ('头', "tou"), ('夸', "kua"),
    ('奇', "qi"), ('套', "tao"), ('奥', "ao"), ('好', "hao"), ('如', "ru"),
    ('妙', "miao"), ('媒', "mei"), ('子', "zi"), ('字', "zi"), ('存', "cun"),
    ('学', "xue"), ('宁', "ning"), ('它', "ta"), ('安', "an"), ('完', "wan"),
    ('宏', "hong"), ('宗', "zong"), ('官', "guan"), ('定', "ding"), ('宝', "bao"),
    ('实', "shi"), ('客', "ke"), ('宣', "xuan"), ('室', "shi"), ('宫', "gong"),
    ('家', "jia"), ('容', "rong"), ('宽', "kuan"), ('宿', "su"), ('密', "mi"),
    ('富', "fu"), ('察', "cha"), ('对', "dui"), ('寻', "xun"), ('导', "dao"),
    ('封', "feng"), ('射', "she"), ('将', "jiang"), ('小', "xiao"), ('少', "shao"),
    ('尔', "er"), ('尚', "shang"), ('就', "jiu"), ('尺', "chi"), ('局', "ju"),
    ('层', "ceng"), ('居', "ju"), ('屋', "wu"), ('屏', "ping"), ('展', "zhan"),
    ('属', "shu"), ('山', "shan"), ('岁', "sui"), ('岛', "dao"), ('工', "gong"),
    ('左', "zuo"), ('巧', "qiao"), ('巨', "ju"), ('差', "cha"), ('己', "ji"),
    ('已', "yi"), ('市', "shi"), ('布', "bu"), ('师', "shi"), ('希', "xi"),
    ('帐', "zhang"), ('带', "dai"), ('帧', "zhen"), ('帮', "bang"), ('常', "chang"),
    ('幅', "fu"), ('幕', "mu"), ('干', "gan"), ('平', "ping"), ('年', "nian"),
    ('并', "bing"), ('广', "guang"), ('序', "xu"), ('库', "ku"), ('应', "ying"),
    ('底', "di"), ('店', "dian"), ('度', "du"), ('座', "zuo"), ('康', "kang"),
    ('建', "jian"), ('开', "kai"), ('异', "yi"), ('式', "shi"), ('引', "yin"),
    ('张', "zhang"), ('弹', "dan"), ('强', "qiang"), ('归', "gui"), ('当', "dang"),
    ('录', "lu"), ('形', "xing"), ('彩', "cai"), ('影', "ying"), ('往', "wang"),
    ('征', "zheng"), ('待', "dai"), ('很', "hen"), ('律', "lv"), ('得', "de"),
    ('循', "xun"), ('微', "wei"), ('德', "de"), ('心', "xin"), ('必', "bi"),
    ('志', "zhi"), ('忙', "mang"), ('快', "kuai"), ('态', "tai"), ('思', "si"),
    ('性', "xing"), ('总', "zong"), ('恢', "hui"), ('息', "xi"), ('恶', "e"),
    ('情', "qing"), ('惠', "hui"), ('想', "xiang"), ('意', "yi"), ('感', "gan"),
    ('慢', "man"), ('懂', "dong"), ('戏', "xi"), ('成', "cheng"), ('我', "wo"),
    ('或', "huo"), ('战', "zhan"), ('截', "jie"), ('戴', "dai"), ('户', "hu"),
    ('房', "fang"), ('所', "suo"), ('扇', "shan"), ('手', "shou"), ('才', "cai"),
    ('打', "da"), ('托', "tuo"), ('扣', "kou"), ('执', "zhi"), ('扩', "kuo"),
    ('扫', "sao"), ('扬', "yang"), ('批', "pi"), ('找', "zhao"), ('技', "ji"),
    ('抄', "chao"), ('把', "ba"), ('抓', "zhua"), ('投', "tou"), ('抖', "dou"),
    ('折', "zhe"), ('护', "hu"), ('报', "bao"), ('拉', "la"), ('拍', "pai"),
    ('拖', "tuo"), ('招', "zhao"), ('拜', "bai"), ('拟', "ni"), ('拥', "yong"),
    ('择', "ze"), ('拼', "pin"), ('拽', "zhuai"), ('拾', "shi"), ('拿', "na"),
    ('持', "chi"), ('挂', "gua"), ('指', "zhi"), ('按', "an"), ('挑', "tiao"),
    ('挖', "wa"), ('挡', "dang"), ('换', "huan"), ('据', "ju"), ('捷', "jie"),
    ('排', "pai"), ('控', "kong"), ('推', "tui"), ('描', "miao"), ('提', "ti"),
    ('插', "cha"), ('搜', "sou"), ('搭', "da"), ('播', "bo"), ('操', "cao"),
    ('支', "zhi"), ('收', "shou"), ('改', "gai"), ('攻', "gong"), ('放', "fang"),
    ('政', "zheng"), ('故', "gu"), ('效', "xiao"), ('敏', "min"), ('教', "jiao"),
    ('散', "san"), ('数', "shu"), ('整', "zheng"), ('文', "wen"), ('料', "liao"),
    ('断', "duan"), ('新', "xin"), ('方', "fang"), ('族', "zu"), ('无', "wu"),
    ('日', "ri"), ('旧', "jiu"), ('早', "zao"), ('时', "shi"), ('明', "ming"),
    ('易', "yi"), ('星', "xing"), ('映', "ying"), ('春', "chun"), ('显', "xian"),
    ('晒', "shai"), ('晓', "xiao"), ('晚', "wan"), ('普', "pu"), ('景', "jing"),
    ('晴', "qing"), ('智', "zhi"), ('暂', "zan"), ('暖', "nuan"), ('暗', "an"),
    ('曲', "qu"), ('更', "geng"), ('最', "zui"), ('月', "yue"), ('有', "you"),
    ('朋', "peng"), ('服', "fu"), ('朗', "lang"), ('望', "wang"), ('期', "qi"),
    ('木', "mu"), ('未', "wei"), ('本', "ben"), ('术', "shu"), ('机', "ji"),
    ('杂', "za"), ('权', "quan"), ('条', "tiao"), ('来', "lai"), ('杨', "yang"),
    ('板', "ban"), ('极', "ji"), ('构', "gou"), ('析', "xi"), ('林', "lin"),
    ('果', "guo"), ('架', "jia"), ('染', "ran"), ('查', "cha"), ('标', "biao"),
    ('栈', "zhan"), ('栏', "lan"), ('树', "shu"), ('校', "xiao"), ('样', "yang"),
    ('核', "he"), ('根', "gen"), ('格', "ge"), ('框', "kuang"), ('案', "an"),
    ('桌', "zhuo"), ('档', "dang"), ('桥', "qiao"), ('桶', "tong"), ('梯', "ti"),
    ('械', "xie"), ('检', "jian"), ('棋', "qi"), ('棒', "bang"), ('植', "zhi"),
    ('概', "gai"), ('模', "mo"), ('横', "heng"), ('次', "ci"), ('欢', "huan"),
    ('欧', "ou"), ('款', "kuan"), ('歌', "ge"), ('止', "zhi"), ('正', "zheng"),
    ('此', "ci"), ('步', "bu"), ('武', "wu"), ('每', "mei"), ('比', "bi"),
    ('毕', "bi"), ('毛', "mao"), ('民', "min"), ('气', "qi"), ('水', "shui"),
    ('永', "yong"), ('求', "qiu"), ('汇', "hui"), ('汉', "han"), ('汗', "han"),
    ('江', "jiang"), ('池', "chi"), ('汤', "tang"), ('汽', "qi"), ('沙', "sha"),
    ('沟', "gou"), ('没', "mei"), ('油', "you"), ('治', "zhi"), ('法', "fa"),
    ('泛', "fan"), ('泡', "pao"), ('波', "bo"), ('注', "zhu"), ('泰', "tai"),
    ('泳', "yong"), ('洁', "jie"), ('洋', "yang"), ('洗', "xi"), ('洞', "dong"),
    ('活', "huo"), ('流', "liu"), ('浅', "qian"), ('测', "ce"), ('浏', "liu"),
    ('浪', "lang"), ('浮', "fu"), ('海', "hai"), ('涂', "tu"), ('消', "xiao"),
    ('涉', "she"), ('液', "ye"), ('涵', "han"), ('淘', "tao"), ('深', "shen"),
    ('混', "hun"), ('清', "qing"), ('渐', "jian"), ('温', "wen"), ('游', "you"),
    ('湖', "hu"), ('源', "yuan"), ('溜', "liu"), ('滑', "hua"), ('滚', "gun"),
    ('满', "man"), ('滤', "lv"), ('演', "yan"), ('漫', "man"), ('激', "ji"),
    ('火', "huo"), ('灯', "deng"), ('灰', "hui"), ('灵', "ling"), ('炫', "xuan"),
    ('点', "dian"), ('炼', "lian"), ('烂', "lan"), ('烈', "lie"), ('热', "re"),
    ('焦', "jiao"), ('然', "ran"), ('照', "zhao"), ('熊', "xiong"), ('熟', "shu"),
    ('燃', "ran"), ('片', "pian"), ('版', "ban"), ('牌', "pai"), ('牛', "niu"),
    ('物', "wu"), ('特', "te"), ('状', "zhuang"), ('狐', "hu"), ('狗', "gou"),
    ('独', "du"), ('猫', "mao"), ('猴', "hou"), ('玄', "xuan"), ('率', "lv"),
    ('玉', "yu"), ('王', "wang"), ('玩', "wan"), ('环', "huan"), ('现', "xian"),
    ('玻', "bo"), ('珍', "zhen"), ('球', "qiu"), ('理', "li"), ('琉', "liu"),
    ('琴', "qin"), ('瓣', "ban"), ('瓦', "wa"), ('瓶', "ping"), ('甘', "gan"),
    ('生', "sheng"), ('用', "yong"), ('田', "tian"), ('由', "you"), ('甲', "jia"),
    ('申', "shen"), ('电', "dian"), ('画', "hua"), ('畅', "chang"), ('界', "jie"),
    ('留', "liu"), ('略', "lve"), ('番', "fan"), ('疑', "yi"), ('疗', "liao"),
    ('登', "deng"), ('白', "bai"), ('百', "bai"), ('的', "de"), ('益', "yi"),
    ('监', "jian"), ('盒', "he"), ('盘', "pan"), ('目', "mu"), ('直', "zhi"),
    ('相', "xiang"), ('盾', "dun"), ('省', "sheng"), ('看', "kan"), ('真', "zhen"),
    ('眼', "yan"), ('着', "zhe"), ('睡', "shui"), ('督', "du"), ('知', "zhi"),
    ('短', "duan"), ('石', "shi"), ('矿', "kuang"), ('码', "ma"), ('研', "yan"),
    ('破', "po"), ('硕', "shuo"), ('硬', "ying"), ('碎', "sui"), ('碗', "wan"),
    ('磁', "ci"), ('示', "shi"), ('社', "she"), ('神', "shen"), ('票', "piao"),
    ('禁', "jin"), ('福', "fu"), ('离', "li"), ('秀', "xiu"), ('私', "si"),
    ('秋', "qiu"), ('种', "zhong"), ('科', "ke"), ('秒', "miao"), ('秘', "mi"),
    ('租', "zu"), ('积', "ji"), ('称', "cheng"), ('移', "yi"), ('程', "cheng"),
    ('稳', "wen"), ('究', "jiu"), ('空', "kong"), ('穿', "chuan"), ('突', "tu"),
    ('窗', "chuang"), ('立', "li"), ('站', "zhan"), ('竞', "jing"), ('章', "zhang"),
    ('童', "tong"), ('端', "duan"), ('竹', "zhu"), ('笑', "xiao"), ('笔', "bi"),
    ('符', "fu"), ('第', "di"), ('等', "deng"), ('策', "ce"), ('签', "qian"),
    ('简', "jian"), ('算', "suan"), ('管', "guan"), ('箱', "xiang"), ('米', "mi"),
    ('类', "lei"), ('精', "jing"), ('糯', "nuo"), ('系', "xi"), ('索', "suo"),
    ('紧', "jin"), ('紫', "zi"), ('累', "lei"), ('繁', "fan"), ('红', "hong"),
    ('约', "yue"), ('级', "ji"), ('纪', "ji"), ('纯', "chun"), ('纳', "na"),
    ('纸', "zhi"), ('纹', "wen"), ('纺', "fang"), ('线', "xian"), ('练', "lian"),
    ('组', "zu"), ('细', "xi"), ('织', "zhi"), ('终', "zhong"), ('经', "jing"),
    ('结', "jie"), ('绘', "hui"), ('给', "gei"), ('统', "tong"), ('继', "ji"),
    ('续', "xu"), ('维', "wei"), ('综', "zong"), ('绿', "lv"), ('缓', "huan"),
    ('编', "bian"), ('缩', "suo"), ('网', "wang"), ('罗', "luo"), ('置', "zhi"),
    ('署', "shu"), ('美', "mei"), ('群', "qun"), ('翻', "fan"), ('老', "lao"),
    ('考', "kao"), ('者', "zhe"), ('耐', "nai"), ('耳', "er"), ('聊', "liao"),
    ('职', "zhi"), ('联', "lian"), ('聚', "ju"), ('背', "bei"), ('能', "neng"),
    ('脉', "mai"), ('脑', "nao"), ('脚', "jiao"), ('脱', "tuo"), ('脸', "lian"),
    ('腾', "teng"), ('自', "zi"), ('至', "zhi"), ('致', "zhi"), ('舞', "wu"),
    ('航', "hang"), ('般', "ban"), ('舰', "jian"), ('良', "liang"), ('色', "se"),
    ('艺', "yi"), ('节', "jie"), ('花', "hua"), ('芳', "fang"), ('若', "ruo"),
    ('英', "ying"), ('苹', "ping"), ('范', "fan"), ('茄', "qie"), ('茶', "cha"),
    ('草', "cao"), ('荣', "rong"), ('药', "yao"), ('获', "huo"), ('菜', "cai"),
    ('蓝', "lan"), ('藏', "cang"), ('虎', "hu"), ('虚', "xu"), ('虫', "chong"),
    ('虹', "hong"), ('蚁', "yi"), ('融', "rong"), ('行', "xing"), ('补', "bu"),
    ('表', "biao"), ('裁', "cai"), ('裂', "lie"), ('装', "zhuang"), ('西', "xi"),
    ('要', "yao"), ('覆', "fu"), ('见', "jian"), ('观', "guan"), ('规', "gui"),
    ('视', "shi"), ('览', "lan"), ('觉', "jue"), ('角', "jiao"), ('解', "jie"),
    ('触', "chu"), ('言', "yan"), ('计', "ji"), ('订', "ding"), ('认', "ren"),
    ('讨', "tao"), ('让', "rang"), ('训', "xun"), ('议', "yi"), ('讯', "xun"),
    ('记', "ji"), ('讲', "jiang"), ('许', "xu"), ('论', "lun"), ('设', "she"),
    ('访', "fang"), ('证', "zheng"), ('评', "ping"), ('识', "shi"), ('词', "ci"),
    ('译', "yi"), ('试', "shi"), ('话', "hua"), ('详', "xiang"), ('语', "yu"),
    ('误', "wu"), ('说', "shuo"), ('请', "qing"), ('读', "du"), ('课', "ke"),
    ('调', "tiao"), ('谈', "tan"), ('谱', "pu"), ('谷', "gu"), ('豆', "dou"),
    ('象', "xiang"), ('豪', "hao"), ('贝', "bei"), ('账', "zhang"), ('货', "huo"),
    ('质', "zhi"), ('购', "gou"), ('贴', "tie"), ('费', "fei"), ('资', "zi"),
    ('赋', "fu"), ('赛', "sai"), ('赞', "zan"), ('超', "chao"), ('越', "yue"),
    ('足', "zu"), ('跑', "pao"), ('距', "ju"), ('跟', "gen"), ('路', "lu"),
    ('跳', "tiao"), ('踏', "ta"), ('踪', "zong"), ('身', "shen"), ('车', "che"),
    ('轨', "gui"), ('转', "zhuan"), ('轮', "lun"), ('软', "ruan"), ('轻', "qing"),
    ('载', "zai"), ('较', "jiao"), ('辅', "fu"), ('辑', "ji"), ('输', "shu"),
    ('辞', "ci"), ('辩', "bian"), ('边', "bian"), ('达', "da"), ('迅', "xun"),
    ('过', "guo"), ('迈', "mai"), ('运', "yun"), ('近', "jin"), ('返', "fan"),
    ('还', "hai"), ('这', "zhe"), ('进', "jin"), ('远', "yuan"), ('连', "lian"),
    ('追', "zhui"), ('退', "tui"), ('送', "song"), ('适', "shi"), ('选', "xuan"),
    ('透', "tou"), ('逐', "zhu"), ('递', "di"), ('途', "tu"), ('通', "tong"),
    ('逛', "guang"), ('速', "su"), ('造', "zao"), ('逻', "luo"), ('逼', "bi"),
    ('遇', "yu"), ('遍', "bian"), ('道', "dao"), ('避', "bi"), ('邮', "you"),
    ('部', "bu"), ('都', "dou"), ('配', "pei"), ('酒', "jiu"), ('酷', "ku"),
    ('醒', "xing"), ('采', "cai"), ('释', "shi"), ('里', "li"), ('重', "zhong"),
    ('量', "liang"), ('金', "jin"), ('针', "zhen"), ('钉', "ding"), ('钟', "zhong"),
    ('钢', "gang"), ('钥', "yao"), ('钮', "niu"), ('钱', "qian"), ('铁', "tie"),
    ('铃', "ling"), ('银', "yin"), ('链', "lian"), ('销', "xiao"), ('锁', "suo"),
    ('错', "cuo"), ('锡', "xi"), ('锦', "jin"), ('键', "jian"), ('镜', "jing"),
    ('长', "chang"), ('门', "men"), ('闪', "shan"), ('闭', "bi"), ('问', "wen"),
    ('间', "jian"), ('闹', "nao"), ('阅', "yue"), ('队', "dui"), ('防', "fang"),
    ('阳', "yang"), ('阴', "yin"), ('阵', "zhen"), ('阶', "jie"), ('阻', "zu"),
    ('附', "fu"), ('降', "jiang"), ('限', "xian"), ('院', "yuan"), ('除', "chu"),
    ('陪', "pei"), ('随', "sui"), ('隐', "yin"), ('隔', "ge"), ('隙', "xi"),
    ('障', "zhang"), ('难', "nan"), ('集', "ji"), ('雕', "diao"), ('雨', "yu"),
    ('雪', "xue"), ('零', "ling"), ('雷', "lei"), ('雾', "wu"), ('需', "xu"),
    ('震', "zhen"), ('露', "lu"), ('青', "qing"), ('静', "jing"), ('非', "fei"),
    ('面', "mian"), ('革', "ge"), ('音', "yin"), ('韵', "yun"), ('页', "ye"),
    ('顶', "ding"), ('项', "xiang"), ('顺', "shun"), ('须', "xu"), ('预', "yu"),
    ('领', "ling"), ('频', "pin"), ('题', "ti"), ('颜', "yan"), ('额', "e"),
    ('风', "feng"), ('飞', "fei"), ('食', "shi"), ('餐', "can"), ('馆', "guan"),
    ('首', "shou"), ('香', "xiang"), ('马', "ma"), ('驱', "qu"), ('验', "yan"),
    ('骑', "qi"), ('高', "gao"), ('魔', "mo"), ('鱼', "yu"), ('鲁', "lu"),
    ('鲜', "xian"), ('鸟', "niao"), ('鸣', "ming"), ('鸿', "hong"), ('鹅', "e"),
    ('鹿', "lu"), ('麦', "mai"), ('麻', "ma"), ('黄', "huang"), ('黑', "hei"),
    ('默', "mo"), ('鼓', "gu"), ('鼠', "shu"), ('齐', "qi"), ('龙', "long"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_strictly_sorted() {
        for win in PINYIN_TABLE.windows(2) {
            assert!(
                win[0].0 < win[1].0,
                "PINYIN_TABLE out of order: {:?} >= {:?}",
                win[0],
                win[1]
            );
        }
    }

    #[test]
    fn matches_chinese_apps_via_pinyin_initials_and_full() {
        assert_eq!(pinyin_initials("火狐浏览器"), "hhllq");
        assert_eq!(pinyin_initials("终端模拟器"), "zdmnq");
        assert_eq!(pinyin_initials("文件管理器"), "wjglq");
        assert_eq!(pinyin_initials("系统设置"), "xtsz");

        assert!(score_match("火狐浏览器", "hh").is_some());
        assert!(score_match("火狐浏览器", "huohu").is_some());
        assert!(score_match("终端", "zd").is_some());
        assert!(score_match("终端", "zhongduan").is_some());
        assert!(score_match("文件管理器", "wj").is_some());
        assert!(score_match("系统设置", "xtsz").is_some());
        assert!(score_match("Firefox ESR", "fire").is_some());
        assert!(score_match("Firefox ESR", "ffx").is_some());
        assert!(score_match("Firefox ESR", "zzzz").is_none());
    }
}

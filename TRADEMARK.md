# OntoDB 商标使用政策

**Trademark Usage Policy**

| 项目    | 内容                                                           |
| ----- | ------------------------------------------------------------ |
| 生效日期  | 2026-12-21（以正式发布日为准）                                         |
| 商标权利人 | Guo Jianzhu（郭建筑）/ OntoValue                                  |
| 注册商标  | **OntoDB by OntoValue**、**OntoValue**、**OntoDB**（均申请中，详见下文「商标清单」）        |
| 联系方式  | 624831343@qq.com · https://ontodb.ai · https://ontovalue.com |
| 配套文件  | 仓库根目录 [LICENSE](./LICENSE)（社区版，Apache-2.0）、[NOTICE](./NOTICE)（含企业版专有许可说明） |

---

## 1. 目的

本政策说明：在法律允许的范围内，你**可以怎样使用**「OntoDB」「OntoDB by OntoValue」「OntoValue」等名称与标识，以及**禁止怎样使用**。

核心原则一句话：

> **社区版代码可以 fork（按 LICENSE），名字不能随便用；企业版代码不可 fork（专有许可）。**

开源许可证（社区版 Apache-2.0 第 6 条）**不授予**商标使用权；企业版为专有许可（见 `NOTICE` 与 `crates/onto-enterprise/LICENSE`），同样不授予商标使用权。本政策不是商标许可本身，而是对**无需事先书面许可的合理使用**的界定；超出本政策范围的使用，须另行取得书面授权。

---

## 2. 商标清单

### 2.1 商标清单（已申请 / Registered）

| 商标 | 状态 | 类别与申请号 | 说明 |
| --- | --- | --- | --- |
| **OntoDB by OntoValue** | 已申请 | 第 9 类：`95531715`；第 42 类：`95531727` | **主保护商标**。完整组合标识，体现「产品名 + 品牌归属」，显著性较强 |
| **OntoValue** | 已申请 | 第 9 类：`93710793`；第 35 类：`93709910` | 品牌主体 / 来源标识 |
| **OntoDB** | 已申请 | 第 42 类：`95533594` | 单独文字商标，与组合商标形成主次搭配 |

> **状态说明**：上表号码为商标注册**申请号**（获准注册后即为注册号）。截至本政策版本日期，各项均处于申请流程中，统一标注 **™**；获准注册后按第 8.1 节改标 **®** 并更新本表状态。

### 2.2 未注册但主张权利的标识（Unregistered Marks）

以下标识在法律允许的最大范围内作为**产品名称、商品名称、有一定影响的商品特有名称**主张保护（含《反不正当竞争法》等）：

| 标识 | 角色 |
| --- | --- |
| **OntoQL** | OntoDB 统一多模查询语言名称 |
| **ontodb** | 软件包名、命令名、crate 名中的小写形式 |
| `ontodb.ai` / ontoql.org / `ontovalue.com` 等域名 | 官方站点与分发渠道 |

> **注册策略说明**：采取「**组合商标为主 + 单独名称同步申请**」的布局——以 **「OntoDB by OntoValue」** 组合商标为主保护，单独的 **「OntoDB」** 亦已在第 42 类提出注册申请（见 2.1）。若单独「OntoDB」因显著性或在先权利障碍未获准，仍依托产品实际使用、开源仓库时间戳、NOTICE/版权声明与本政策形成**使用与来源指向**的证据链，配合《反不正当竞争法》条款维权。「OntoDB」在第 42 类之外的类别上，以及上表未申请标识，同样按本节主张权利。

### 2.3 其他产品线名称

「OntoDB-Edge」「OntoDB Cloud」「OntoDB Enterprise」「OntoDB Cloud」等名称归同一权利人所有，使用规则参照本政策精神执行；若另有专项政策，以专项政策为准。

---

## 3. 总原则：版权许可 ≠ 商标许可

| 你拿到的权利 | 你没拿到的权利 |
|--------------|----------------|
| 按 [LICENSE](./LICENSE) 复制、修改、分发、再许可**社区版代码** | 以「OntoDB」等名义**标识自己的产品/服务/公司** |
| 在兼容、互操作、指称意义上提及 OntoDB | 使用我们的 **logo、图标、品牌视觉** |
| 写教程、评测、博客时使用产品名进行指称 | 暗示**官方合作、官方认证、官方授权** |
| 基于**社区版源码**做自己的发行版（须改名并遵守下文） | 复制、修改、分发**企业版代码**（专有许可，不在开源范围内） |
| — | 注册含 OntoDB / OntoValue 的**商标、域名、软件包名**（见第 7 节） |

---

## 4. 允许的使用（无需事先书面许可）

在**如实、不混淆、不暗示官方关系**的前提下，下列用法是允许的：

### 4.1 指称性使用（Nominative / Referential Use）

- 在文档、教程、博客、论文、会议演讲、对比评测中**提及** OntoDB 的功能、性能、兼容性；
- 说明你的软件「基于 OntoDB」「使用 OntoDB 作为存储引擎」「与 OntoDB 兼容」；
- 在技术架构图、依赖列表、`package.json` / `Cargo.toml` 的描述字段中如实写明依赖了 OntoDB。

### 4.2 兼容与互操作声明

允许使用**纯文字**的兼容声明（禁止使用官方 logo 拼贴「兼容」徽章，除非另获授权），推荐写法见第 5 节。

### 4.3 开发者与社区身份

- 「OntoDB 贡献者」「OntoDB community member」等身份描述，须属实；
- 个人简历、公司技术栈介绍中如实列出 OntoDB，不得写成「OntoDB 团队 / OntoDB 官方」等主体身份（官方身份由权利人认定）。

### 4.4 分发官方构建产物

按 LICENSE 分发**未改名的社区版官方构建**时：

- 必须保留 `NOTICE`、版权与商标声明；
- 不得修改启动横幅、HTTP 头（如 `X-Powered-By`）中的版权/品牌信息；
- 不得在安装包、域名、商店页中把「OntoDB」放在**你的产品名**位置。

### 4.5 媒体与非商业评述

新闻报道、学术讨论、非商业评论中使用 OntoDB 名称，允许且不要求授权。

---

## 5. 「OntoDB 兼容 / Compatible」文字规范

### 5.1 推荐写法（允许）

```text
Works with OntoDB
Compatible with OntoDB
基于 OntoDB / 与 OntoDB 兼容
Powered by OntoDB          # 仅当实质集成，且不暗示官方背书
Requires OntoDB ≥ x.y
```

### 5.2 要求

1. **兼容声明须属实**：你的实现须实际通过可复现的兼容验证（接口/协议/OntoQL 子集等），不得虚假宣称；
2. **来源清晰**：你的产品须有自己的名称，OntoDB 只出现在修饰语/说明句中，例如：

   | ✅ 允许 | ❌ 禁止 |
   |---------|---------|
   | **Acme Analytics**（powered by OntoDB） | **OntoDB Analytics** |
   | Acme — *compatible with OntoDB* | *OntoDB-Compatible Edition by Acme*（若暗示官方渠道） |
   | 本软件兼容 OntoDB HTTP API | 本软件是 OntoDB 企业版 |

3. **不得使用官方 logo** 制作「兼容徽章」；纯文字声明即可；
4. 若兼容性因版本变化失效，须及时更新或撤下声明。

---

## 6. 禁止的使用

下列行为**一律禁止**（法律另有强制规定者除外）：

1. **作为产品/服务/公司名**  
   将「OntoDB」「OntoDB by OntoValue」或近似名称（含 OntoDB 的变体、音译、字序调换）用作**自己的**产品名、服务名、App 名、云服务名、公司名、店铺名。

2. **注册商标与域名**  
   在中国或其它法域申请注册含「OntoDB」「OntoValue」「OntoQL」或近似字样的商标；注册或使用 `ontodb.*`、`ontovalue.*` 等域名（已存在的官方域名除外）；在 npm/crates.io/PyPI/Docker Hub 等注册 `ontodb` 主包名用于发布**非官方**软件（见第 7 节）。

3. **暗示官方关系**  
   使用「官方」「原厂」「认证」「授权代理」「OntoDB Team 出品」等表述，除非与权利人另有书面协议。

4. **品牌视觉挪用**  
   使用或改绘官方 logo、图标、吉祥物、专属字体组合、品牌色标识组合；将 OntoDB logo 放在你的产品主视觉位置。

5. **混淆性改名发行**  
   fork 后仅做微小改动，仍以「OntoDB」或「OntoDB xx 版」名义分发，使用户误认为官方分支或官方企业版。

6. **贬损与滥用**  
   将 OntoDB 名称用于违法、违公序良俗、恶意软件、欺诈站点，或以损害品牌声誉的方式使用。

7. **删除品牌与版权指向**  
   在官方或基于官方的分发中删除 NOTICE、版权头、商标声明、启动输出与响应头中的来源标识（LICENSE 第 4 条版权/署名要求同样适用）。

---

## 7. Fork、衍生版与软件包命名

### 7.1 Fork 自用（内部使用）

- 允许。按 LICENSE 使用，**内部**继续叫 OntoDB 通常可接受（仅限**社区版**；企业版代码为专有许可，不在 fork 授权范围内）；
- 若对外提供服务、对外销售或应用商店上架，须遵守 7.2 改名规则。

### 7.2 对外分发的衍生版（必须改名）

对外分发的 fork / 衍生发行版须满足：

| 要求 | 说明 |
|------|------|
| **自有名称** | 为衍生版取**明显不同**的新名称，且不得含 OntoDB 作为主体识别部分 |
| **来源披露** | 在 README/关于页写明：「Based on OntoDB. OntoDB is a trademark of Guo Jianzhu (OntoValue). 本软件与 OntoValue 无官方隶属关系。」 |
| **区分企业版** | 不得将衍生版命名为「OntoDB 企业版 / Enterprise / 商业版」等，除非来自官方 |
| **变更说明** | 说明相对上游的实质修改，避免用户误以为是官方版本 |

### 7.3 软件包与代码标识

| 场景 | 允许 | 禁止 |
|------|------|------|
| 依赖声明 `ontodb = "x.y"` | ✅ 真实依赖官方包 | 用近似包名冒充官方 |
| 自有 CLI 命令 | 用你自己的命令名 | 将 `ontodb` 命令作为你的独立产品主命令对外销售 |
| 容器镜像 | `acme/ontodb-client`、`acme/app-uses-ontodb` | `ontodb/official`、`ontodb/enterprise`（非官方） |
| 代码内 crate/module 名 | 技术上可引用 | 在门面产品名上使用 OntoDB 作为商标性使用 |

> 纯粹的**技术依赖声明**（package 名、import 名）属于指称性使用，允许；**营销与产品命名**上的商标性使用，禁止。

---

## 8. 正确标注与归属声明

### 8.1 符号

- 「OntoDB by OntoValue」「OntoValue」「OntoDB」均处于**申请中**：获准注册前标注 **™**；获准注册后首次及突出使用时改标 **®**；
- 未注册标识「OntoQL」「ontodb」等可标注 **™** 以宣示权利主张；
- 文案中体现归属时推荐写法（获准注册前）：

```text
OntoDB by OntoValue™
OntoDB™ is a trademark application of Guo Jianzhu (OntoValue).
「OntoDB」是 Guo Jianzhu（OntoValue）的产品名称/商标（申请中）。
```

获准注册后将上式 **™** 改为 **®**，并将 "trademark application of" 改为 "a registered trademark of"。

### 8.2 标准归属行（建议放入衍生品与文档页脚）

```text
OntoDB and the OntoDB logo are trademarks of Guo Jianzhu (OntoValue).
Use of these trademarks is subject to the OntoDB Trademark Usage Policy
(https://gitee.com/ontovalue/ontodb/blob/master/TRADEMARK.md).
```

---

## 9. 何时需要书面许可

下列情形须事先取得权利人**书面**许可：

1. 联合品牌、联合发布会、渠道代理、培训认证；
2. 使用官方 logo 或任何品牌视觉资产；
3. 付费广告中把「OntoDB」作为关键词以外的**广告标题/产品名**投放（含搜索广告品牌词使用方式的争议情形）；
4. 「官方合作伙伴 / 认证工程师 / 认证集成商」等认证体系；
5. 您认为自己落入本政策灰色地带、但商业上重要的使用。

申请请邮件：**624831343@qq.com**，主题注明「OntoDB Trademark License」。

---

## 10. 侵权与投诉

1. 发现疑似侵权（抢注商标、仿冒站点、混淆性产品名），欢迎向上述邮箱举报；
2. 权利人保留发送警告函、行政投诉、平台投诉（Gitee/GitHub/应用商店/域名争议）、民事诉讼等权利；
3. 对善意、轻微且可改正的误用（如文档用词不当），通常以**通知改正**为主；对恶意抢注与仿冒，将直接采取法律措施。

---

## 11. 政策修订

- 本政策可能不定期更新；更新后以本文件在官方仓库中的版本为准；
- 版本日期与生效日期见文首表格；
- 重大变更（如扩大禁止范围）将尽量在 `README` / Release Notes 中说明；
- 继续使用相关标识，视为接受更新后的政策。

---

## 12. 与其它文件的关系

| 文件 | 关系 |
|------|------|
| `LICENSE`（Apache-2.0） | 管**社区版代码**的版权许可；第 6 条明确不授予商标 |
| `NOTICE` | 版权、来源声明与**社区版/企业版许可划分**；分发时必须保留。企业版（`onto-enterprise` 及 `enterprise` 特性）为**专有许可**，见 `crates/onto-enterprise/LICENSE`，不在开源许可范围内 |
| `CONTRIBUTING.md` | 贡献流程；商标政策不因贡献而转让 |
| 本政策 `TRADEMARK.md` | 管**名称、logo、品牌**的使用边界 |

本政策不构成对任何专利、著作权的许可，也不替代 LICENSE 与企业版商业许可协议。若本政策与书面商标许可协议冲突，以书面协议为准。

---

## 附录 A · 快速自查表

| 我想… | 可以吗？ |
|-------|----------|
| 博客写「我们用 OntoDB 做了…」 | ✅ 可以 |
| 产品叫「OntoDB 智能分析」 | ❌ 不可以 |
| 产品叫「Acme（兼容 OntoDB）」 | ✅ 可以（声明须属实） |
| 把 logo 放到自己官网首页 | ❌ 须书面许可 |
| fork 后改名「OntoGraph」对外卖 | ✅ 可以（须披露 Based on OntoDB + 免责） |
| fork 后仍叫「OntoDB 社区增强版」卖 | ❌ 不可以 |
| 注册域名 `ontodb-tool.com` | ❌ 不可以 |
| crates.io 发布依赖 `ontodb` 的客户端 | ✅ 可以（包名勿冒充官方） |
| 对外说「我们是 OntoDB 官方」 | ❌ 不可以 |
| 内部私有部署 fork 且不对外品牌化 | ✅ 通常可以 |

---

*© 2026 Guo Jianzhu (郭建筑). All rights reserved. OntoDB by OntoValue, OntoValue and OntoDB are pending trademark applications of the rights holder. "OntoDB" and "OntoQL" are also protected as product names under applicable law.*

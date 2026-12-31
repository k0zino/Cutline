# 从 ChatGPT 调用 Cutline

在 ChatGPT 桌面版支持本机插件的 Codex 会话中，模型可以调用 Cutline 看帧、剪辑、检查预览和导出。Cutline 窗口可以同时打开，用来手剪和回看。若要从 Cutline 里使用 ChatGPT 套餐，见[模型设置](../../README.md#在-cutline-里登录)。两个入口独立配置。

## Linux 本机插件

1. 确保 `cutline`、`ffmpeg`、`ffprobe` 在桌面应用的 `PATH` 中。下载的 Linux 核心文件需有可执行权限。多个版本共存时，给插件的 `CUTLINE_BIN` 指定要使用的绝对路径。
2. 在仓库根目录用与桌面版共用配置的 Codex CLI 安装[本地插件](../codex/)：

   ```sh
   codex plugin marketplace add "$PWD/integrations/codex"
   codex plugin add cutline@cutline-local
   codex plugin list
   codex mcp list
   ```

3. 重启 ChatGPT，在插件目录中确认 **Cutline** 已启用。开一个支持本地工具的新会话，选择 Cutline 或输入 `@Cutline`。先指定一个可以分享的素材文件夹：

   > 用 Cutline 打开「我的素材文件夹的绝对路径」，先看画面，给我三个不同的开场，告诉我对应的时间段。先别剪。
   >
   > 把第二个开场接上第一个方案的后半段，剪一版，回看切点。不要覆盖源文件。
   >
   > 把刚才那版导出为 MP4、SRT 和 FCPXML，放到工作区的「交付」目录。

插件通过 `cutline mcp serve` 通信，默认与桌面版共用 Linux 用户数据目录。首次打开会绑定目录并导入素材，重开沿用原项目。请保留宿主的权限提示。模型服务可能收到文件名、路径、抽帧和台词；媒体处理、渲染和文件交付在本机进行。移除可使用 `codex plugin remove cutline@cutline-local` 和 `codex plugin marketplace remove cutline-local`，项目文件会保留。

## ChatGPT 网页

网页自定义 MCP 需要单独配置[私有 Secure MCP Tunnel 或带认证的 HTTPS 服务](https://developers.openai.com/apps-sdk/deploy/connect-chatgpt)。仅安装本地插件时，网页没有访问本机的通道。官方隧道支持本机 stdio 服务，要求平台组织授予隧道权限、关联目标工作区，并为 `tunnel-client` 配置单独的运行密钥。连接入口在 [ChatGPT Plugins](https://chatgpt.com/plugins) 的 **Add custom MCP server → Tunnel**。

本仓库未启用外网访问。桌面 HTTP 服务只允许本机访问，不能直接转发。现有 stdio 工具允许宿主指定项目文件夹；远程部署前应将服务隔离到只含授权素材和独立项目数据的环境，限制可访问路径、用户及写入权限，不要将拥有整个个人目录访问权的进程接入共享隧道。

## 验证范围

在隔离配置中用 Codex CLI 0.180.0 和 Linux ChatGPT 桌面版内置 Codex 0.180.0-alpha.5.1 安装插件。两个引擎均可加载 Skill、发现七个工具。通过 app-server 直接调用 `mcpServer/tool/call`，将 4 秒、24 fps 合成片剪成 72 帧，加入两条中文字幕，检查源素材与时间线 JPEG，重放同一请求未增版，导出 3 秒 MP4、SRT、FCPXML 1.10 和 11 个文件的工程包。桌面窗口内模型自主选工具、网页授权和 Final Cut Pro 真机导入尚未验证。

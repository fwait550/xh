import { ref } from "vue";

import { panels } from "./panels";
const messages = {
  ...panels,
  "Drafts unavailable": "无法获取草稿",
  "Text drafts sync to paired control devices":
    "文本草稿将同步到已配对的控制设备",
  "Draft sync off. Previous copies expire in 30 days.":
    "已关闭草稿同步。原有副本将在 30 天后过期。",
  "Attach up to four images": "最多添加 4 张图片",
  "Choose an image up to 32 MB": "请选择不超过 32 MB 的图片",
  "Image exceeds the upload limit. Choose a smaller image.":
    "图片超过上传限制，请选择较小的图片。",
  "Remove image": "移除图片",
  "Add instructions…": "追加指令…",
  "Message xh…": "给 xh 发消息…",
  "Attach image": "添加图片",
  "Sync text drafts": "同步文本草稿",
  Model: "模型",
  Effort: "思考等级",
  Auto: "自动",
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "极高",
  minimal: "最低",
  none: "无",
  "Cancel task": "取消任务",
  "Queue (Alt+Enter)": "排队发送 (Alt+Enter)",
  Queue: "排队发送",
  Send: "发送",
  "Send (Enter)": "发送 (Enter)",
  "Append draft from {name}": "追加来自 {name} 的草稿",
  Workspace: "工作区",
  "Connect this device": "连接这台设备",
  "Run this command in your terminal to get a single-use code. It expires in two minutes.":
    "在终端运行以下命令，获取两分钟内有效的一次性配对码。",
  "Copy command": "复制命令",
  "Select the command to copy it manually.": "请选中命令并手动复制。",
  "Device name": "设备名称",
  "My laptop": "我的笔记本电脑",
  "Pairing code": "配对码",
  "Paste code": "粘贴配对码",
  "Connect device": "连接设备",
  "Device paired": "设备已配对",
  "Only pair devices you trust. Control access lets this device run tasks on your machine.":
    "请仅配对可信设备。获得控制权限的设备可以在这台主机上执行任务。",
  "Pairing failed. Check the device name and use a fresh code.":
    "配对失败，请检查设备名称并使用新的配对码。",
  "Pair this device to continue": "请先配对此设备",
  "invalid device": "设备信息无效",
  "Invalid JSON response": "服务器响应格式无效",
  "No model configured. Set provider in settings.json before sending a message.":
    "未配置模型，请先在主机的 settings.json 中设置 provider。",
  "New session": "新建会话",
  "Main agent": "主代理",
  "Recent directories": "近期目录",
  "Message {name}…": "向 {name} 发送消息…",
  "Send to {name}": "发送给 {name}",
  "Search sessions": "搜索会话",
  Sessions: "会话",
  "Close sessions": "关闭会话列表",
  "Other hosts": "其他主机",
  "Pair hosts with xh remote.": "使用 xh remote 配对主机。",
  "{count} active": "{count} 个活动会话",
  offline: "离线",
  "No matches": "没有匹配的会话",
  "No sessions yet": "暂无会话",
  "Offline history": "离线历史",
  "Remove offline copies": "删除离线副本",
  "Save offline history on this device": "在此设备保存离线历史",
  "Offline copies enabled for up to 10 sessions on this device":
    "已开启离线历史，此设备最多保存 10 个会话",
  "Offline copies removed": "已删除离线副本",
  "Unable to retrieve hosts": "无法获取主机列表",
  "Unable to revoke this device": "无法撤销此设备的授权",
  Notifications: "通知",
  "Disconnect this device": "断开此设备",
  "System notifications are unavailable on this device.":
    "此设备不支持系统通知。",
  "Enable notifications in your browser settings.":
    "请在浏览器设置中开启通知。",
  "Unable to disable push. Check the connection.":
    "无法关闭推送，请检查网络连接。",
  "Push notifications enabled": "已开启推送通知",
  "Notifications on while connected": "已开启在线通知",
  "Notifications off": "通知已关闭",
  "Task finished": "任务已结束",
  "Agent approval requested": "子代理正在等待审批",
  "Connecting…": "正在连接…",
  "Reconnecting…": "正在重新连接…",
  "Export session": "导出会话",
  "Download text history": "下载文本历史",
  "Session details": "会话详情",
  "Read-only device": "只读设备",
  "Your sessions": "我的会话",
  "Open a session from the sidebar.": "从侧栏打开会话。",
  "Open a session from the sidebar or start one on this machine.":
    "从侧栏打开会话，或在此主机上新建会话。",
  "Back to workspace": "返回工作区",
  Close: "关闭",
  "Working directory": "工作目录",
  "Absolute path on the host": "主机上的绝对路径",
  "Browse directories": "浏览目录",
  "Parent directory": "上级目录",
  "Home directory": "主目录",
  "Select this directory": "选择此目录",
  "No subdirectories": "没有子目录",
  "Loading directories…": "正在加载目录…",
  "Cannot open this directory.": "无法打开此目录。",
  "Access mode": "访问模式",
  Read: "只读",
  Edit: "编辑",
  Full: "完全访问",
  "Tools run with the host account’s permissions, including outside this directory.":
    "工具使用主机账号的权限，也可访问工作目录以外的路径。",
  "Full access includes running shell commands.":
    "完全访问允许执行 Shell 命令。",
  "Create session": "创建会话",
  "Cannot reach xh server.": "无法连接 xh 服务。",
  Offline: "离线",
  Retry: "重试",
  "Failed to fetch": "网络请求失败",
  Unauthorized: "未授权",
  "directory must be absolute": "请输入绝对路径",
  "invalid directory": "工作目录无效",
  "directory is not a directory": "所选路径不是目录",
  "Light theme": "切换为浅色主题",
  "Dark theme": "切换为深色主题",
  "Subscriptions & Providers": "订阅与登录",
  Provider: "服务商",
  "Provider: {name}": "服务商：{name}",
  "Default provider": "默认服务商",
  "Manage model provider subscriptions and API keys on this host.":
    "管理此主机上的模型服务商订阅与 API 密钥。",
  "Loading providers…": "正在加载服务商…",
  "No providers available.": "暂无可用服务商。",
  "Filter providers…": "筛选服务商…",
  "No matching providers.": "没有匹配的服务商。",
  Connected: "已连接",
  "Not connected": "未连接",
  "Sign in with an account": "账号 / 订阅登录",
  "Sign in with an API key": "API 密钥登录",
  "API key configured": "已配置 API 密钥",
  "Subscription configured": "已配置订阅登录",
  "Account configured": "已配置账号登录",
  "Set API key": "配置密钥",
  "Update key": "更新密钥",
  "Sign in": "登录",
  Reconnect: "重新连接",
  "Log out": "退出登录",
  "Logged out of {name}": "已退出 {name}",
  "No saved credentials for {name}": "未找到 {name} 的已保存凭据",
  "Choose a sign-in method": "选择登录方式",
  "Open authorization page": "打开授权页面",
  "Copy link": "复制链接",
  "Link copied": "已复制链接",
  "Copy failed. Please copy manually.": "复制失败，请手动复制。",
  "Paste callback URL or authorization code (for remote/SSH browser):":
    "粘贴回调链接或授权码（适用于远程/SSH 浏览器）：",
  "Paste callback URL or code…": "粘贴回调链接或授权码…",
  "Waiting for browser callback…": "正在等待浏览器回调…",
  "Verification code": "验证码",
  "Copy code": "复制验证码",
  "Code copied": "已复制验证码",
  "Open verification page": "打开验证页面",
  "Waiting for verification…": "正在等待验证完成…",
  "Completing sign-in…": "正在完成登录…",
  "{name} connected": "{name} 已连接",
  "New session with this provider": "使用此服务商新建会话",
  "Sign-in failed": "登录失败",
  "Try again": "重试",
  Back: "返回",
  Submit: "提交",
  "Submitting…": "正在提交…",
  "Cancelling…": "正在取消…",
  Refresh: "刷新",
  "Already using {name}": "当前会话已在使用 {name}",
  "Create a new session to use {name}": "请新建会话以使用 {name}",
  Usage: "用量",
  "Account Usage & Quota": "账号用量与额度",
  "Loading remote quota from signed-in accounts…": "正在从已登录账号查询远端额度…",
  "No signed-in accounts with remote quota reporting. Sign in with an account first.":
    "暂无支持远端额度查询的已登录账号，请先使用账号登录。",
  "resets soon": "即将重置",
} as const;

type Locale = "zh-CN" | "en";
export function preferredLocale(saved: string | null, browser: string): Locale {
  if (saved === "en" || saved === "zh-CN") return saved;
  return /^zh(?:-|$)/i.test(browser) ? "zh-CN" : "en";
}
export const locale = ref(
  preferredLocale(
    typeof window === "undefined" ? null : window.localStorage.xhLanguage,
    globalThis.navigator?.language ?? "en",
  ),
);
export function label(key: string): string {
  return locale.value === "zh-CN" && Object.hasOwn(messages, key)
    ? messages[key as keyof typeof messages]
    : key;
}
export function t(
  key: keyof typeof messages & string,
  values?: Record<string, string | number>,
): string {
  const text = label(key);
  return values
    ? text.replace(/\{(\w+)\}/g, (match, name) => String(values[name] ?? match))
    : text;
}

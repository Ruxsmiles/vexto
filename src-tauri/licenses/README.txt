Vexto 随包分发的第三方程序许可说明
=====================================

本目录只包含许可文本，不是程序源码。

aria2c（下载引擎 sidecar）
-------------------------
许可：GNU General Public License, Version 2（GPLv2）
许可全文：aria2-COPYING
版本与二进制校验值：aria2-VERSION.txt

源码获取方式（GPLv2 §3 要求）：
aria2 是独立可执行文件，Vexto 只通过 127.0.0.1 的 JSON-RPC 与它通信，
使用的是官方 release 的未修改原版二进制。对应版本的完整源码可从项目官方仓库获取：

  https://github.com/aria2/aria2
  对应 tag：release-1.37.0

如需书面要约或在三年内索取该版本源码，请从上述仓库按 tag 下载；
本程序不分发 aria2 的修改版，也不把它的代码合并进 Vexto 主程序。

PaddleOCR PP-OCRv4 模型（截图 / 预览 OCR）
------------------------------------------
许可：Apache License 2.0（模型权重）
来源、文件与校验说明：paddleocr-models-NOTICE.txt
许可全文：pure-onnx-ocr-Apache-2.0.txt
推理库 pure-onnx-ocr / tract 同为 Apache-2.0。

华为分享协议实现
----------------
Vexto 的华为分享接收 / 发送为独立实现，仅依据公开协议事实，
未拷贝 anDrop（GPL-3.0-only）或 nekodrop（GPL-2.0）的源码、注释或文档。
新增 Rust 依赖：
  rsa 0.9 / aes-gcm 0.10 / hmac 0.12 / sha1 0.10 / sha2 0.10 /
  base64 0.22 / uuid 1 / if-addrs 0.13
许可：MIT OR Apache-2.0；if-addrs 为 MIT OR BSD-3-Clause。
未引入 GPL/AGPL 的 Rust crate。
协议边界与 clean-room 说明见 docs/08-DECISIONS.md ADR-107 / ADR-108。
支持系统：HarmonyOS 6.0.1 及以上；HarmonyOS 4.2 的旧华为分享不在支持范围。

邮件工具
--------
新增 Rust 依赖：
  async-imap 0.10（MIT OR Apache-2.0）
  async-native-tls 0.6（MIT OR Apache-2.0；Windows 上使用系统 SChannel）
  mail-parser 0.10（Apache-2.0 OR MIT）
  lettre 0.11（MIT）
  futures-util 0.3（MIT OR Apache-2.0）
全部走 native-tls，未引入 openssl-sys / aws-lc-sys / CMake / NASM。
授权码使用 Windows DPAPI 加密后写入配置，不引入 OAuth2。

Vexto 主程序的依赖均为 MIT / Apache-2.0 / BSD-3-Clause 等宽松许可，
未引入任何 GPL/AGPL 的 Rust crate（见 docs/07-LICENSING.md §7.5）。

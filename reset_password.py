#!/usr/bin/env python3
"""
密码重置脚本 - 用于部署环境
删除旧的密码文件并重新初始化（支持 NCM_ACCESS_PASSWORD 环境变量，否则生成随机密码）
"""
import os
import sys

script_dir = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, script_dir)


def reset_password() -> bool:
    print("=" * 60)
    print("密码重置脚本")
    print("=" * 60)

    try:
        from ncm.config import ACCESS_PASSWORD_FILE
        from ncm.utils.access_password import AccessPasswordManager

        if os.path.exists(ACCESS_PASSWORD_FILE):
            print(f"\n1. 删除旧的密码文件: {ACCESS_PASSWORD_FILE}")
            os.remove(ACCESS_PASSWORD_FILE)
            print("   ✅ 已删除")
        else:
            print(f"\n1. 密码文件不存在: {ACCESS_PASSWORD_FILE}")

        print("\n2. 清除内存缓存与历史会话")
        AccessPasswordManager.reset_cache()
        print("   ✅ 缓存与会话已清除")

        print("\n3. 重新初始化密码系统 (PBKDF2-HMAC-SHA256)")
        AccessPasswordManager.initialize()
        print("   ✅ 初始化完成")

        if os.environ.get("NCM_ACCESS_PASSWORD"):
            print("\n已使用环境变量 NCM_ACCESS_PASSWORD 完成初始化。")
        else:
            print("\n已生成新的随机初始密码（详见上方初始化日志）。")

        print("\n" + "=" * 60)
        return True
    except Exception as e:
        print(f"\n❌ 错误: {e}")
        import traceback
        traceback.print_exc()
        return False


if __name__ == "__main__":
    success = reset_password()
    sys.exit(0 if success else 1)

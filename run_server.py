import logging
import os
import uvicorn
from ncm.config import DEV_MODE

if __name__ == "__main__":
    logging.getLogger("uvicorn.error").setLevel(logging.ERROR)
    host = os.environ.get("HOST", "0.0.0.0")
    port = int(os.environ.get("PORT", "7997"))

    if DEV_MODE:
        print(f"🔧 开发模式：启用热重载 ({host}:{port})")
        uvicorn.run("ncm.main:app", host=host, port=port, reload=True, log_level="info")
    else:
        print(f"🚀 生产模式：单进程 + 有界线程池 ({host}:{port})")
        uvicorn.run("ncm.main:app", host=host, port=port, log_level="info")

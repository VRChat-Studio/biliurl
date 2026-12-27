import logging
import uvicorn
from ncm.config import DEV_MODE

if __name__ == "__main__":
    logging.getLogger("uvicorn.error").setLevel(logging.ERROR)

    if DEV_MODE:
        print("🔧 开发模式：启用热重载")
        uvicorn.run("ncm.main:app", host="0.0.0.0", port=7997, reload=True, log_level="info")
    else:
        print("🚀 生产模式：单进程 + 有界线程池")
        uvicorn.run("ncm.main:app", host="0.0.0.0", port=7997, log_level="info")

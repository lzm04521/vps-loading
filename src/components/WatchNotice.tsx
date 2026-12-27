import { useEffect } from "react";
import { Button, App as AntApp } from "antd";
import { useNavigate } from "react-router-dom";
import { useTranslation } from "react-i18next";
import { noticeTake, onStatusEvent } from "../api/ipc";

/**
 * 升级后没找回的关注：启动时和每次"采集完成"之后各取一次通知（后端取走即清），
 * 有内容就在右下角弹提示，引导去库存页重新关注
 */
export default function WatchNotice() {
  const { t } = useTranslation();
  const { notification } = AntApp.useApp();
  const navigate = useNavigate();

  useEffect(() => {
    const check = async () => {
      try {
        const notice = await noticeTake();
        if (!notice || notice.items.length === 0) return;
        notification.warning({
          message: t("watchNotice.title", { count: notice.items.length }),
          description: (
            <div>
              <div>{t("watchNotice.body")}</div>
              <ul style={{ margin: "8px 0 0", paddingLeft: 18 }}>
                {notice.items.map((item) => (
                  <li key={`${item.vendorName}/${item.seriesName}/${item.name}`}>
                    {item.vendorName} · {item.seriesName} · {item.name}
                  </li>
                ))}
              </ul>
            </div>
          ),
          placement: "bottomRight",
          duration: 0,
          btn: (
            <Button
              size="small"
              type="primary"
              onClick={() => {
                notification.destroy();
                navigate("/products");
              }}
            >
              {t("watchNotice.go")}
            </Button>
          ),
        });
      } catch (e) {
        // 后端还没就绪这类瞬时失败不打扰用户；下一次采集完成后会再取
        console.warn("watch notice check failed:", e);
      }
    };
    void check();
    // 引擎状态事件：采集完成时再取一次。非 Tauri 环境（测试）下订阅失败，忽略
    const unlisten = onStatusEvent((ev) => {
      if (ev.state === "done") void check();
    });
    return () => {
      void unlisten
        .then((fn) => fn())
        .catch(() => undefined);
    };
  }, [notification, navigate, t]);

  return null;
}

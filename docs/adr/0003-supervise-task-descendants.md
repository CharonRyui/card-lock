# 用同一套监督逻辑等待任务后代退出

目标机上的 systemd 249 不支持 `ExitType=cgroup`，但仍能创建任务 cgroup 和保存锁文件描述符。所有版本统一让 `card-lock` 内部监督进程留在任务 cgroup 中，用 Linux subreaper 等待普通 detach 的后代；不保留两套启动逻辑。监督进程异常退出时由 systemd 停止整组，daemon 在原 cgroup 确认清空且锁可取得后才清理登记。

# 在调用者的命名空间内启动，用 scope 跟踪任务

后续变更：v2 启动与跟踪路径已由 [ADR 0005](0005-v2-source-subgroup.md) 取代。

常驻 Apptainer 的调用者必须在原容器内运行训练，宿主机 systemd 用户服务启动的命令无法继承该环境。客户端改为直接启动监督进程和训练命令，daemon 通过用户级 scope 跟踪任务。在 cgroup v1 和没有 `SO_PEERPIDFD` 的内核上，宿主机 helper 以提交账号打开任务组的 `cgroup.procs`，监督进程写入 `0` 将自身入组。

cgroup v2 不允许非特权进程自行跨未委派的共同祖先迁移。内核支持 `SO_PEERPIDFD` 时，daemon 从 socket 取得监督进程的身份和存活句柄，以提交账号请求 systemd 用户管理器创建包含该进程的 scope。需要跨委派边界时，由 systemd 按 UID 校验并协调迁移。daemon 不以 root 写入对端 PID，也不交付 root 权限的描述符。失败则不放行任务。

此决策取代 ADR 0001、0002 中由 systemd 持锁的方式：daemon 持有锁描述符，SQLite 登记在 daemon 不运行时继续保留任务占卡信息。新任务在登记持久化且确认入组后才放行；回收需要确认原 scope 已退出并能取得全部锁。保留 ADR 0003 的子进程监督，但监督进程异常退出不再自动清退整个 scope；存活的后代继续占卡，可由管理员清退。

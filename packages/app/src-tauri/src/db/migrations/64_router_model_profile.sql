-- Router 模型是 profile 引用，不复制凭据。NULL 表示继承全局/发起者/成员好默认。
ALTER TABLE projects ADD COLUMN router_model_profile_id TEXT REFERENCES model_profiles(id) ON DELETE RESTRICT;
